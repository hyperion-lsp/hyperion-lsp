# Changelog

## Unreleased

### Fixed

- **Stopping A Run No Longer Ends Other Processes On Ubuntu 24.04 (`hyperion-lsp`)**:
  - Hyperion stopped a compiler or program it had started, for example one that timed out or was cancelled, with `kill -TERM -<pid>`. The `kill` that Ubuntu 24.04 ships (procps-ng 4.0.4) reads that as `kill -TERM -1` when the process number begins with a 1, and signals every process of the user, which can end the whole login session. Hyperion now signals the process group directly.
- **No "Unused import" On Imports That Are Used (`hyperion-lsp`)**:
  - An import used only as a class literal (`Marker.class`), a method reference (`Callback::run`, `Widget::new`), a type pattern (`case Circle c`) or a Javadoc reference (`{@link Doc}`, `@see`, `@throws`) was reported as unused, with a quick fix that removed it and broke the file. The check listed the syntactic positions an import could be used in, and the list was incomplete. It now reports an import only when its name appears nowhere in the file's code or Javadoc references.
  - A module import (`import module java.base;`) is no longer reported as an unused import named after the module's last segment.
- **Nested Classes See The Members Their Enclosing Class Inherits (`hyperion-semantics`, `hyperion-lsp`)**:
  - In `class Child extends Parent { class Inner { ... helper() ... count ... } }`, a field or method that `Child` inherits from `Parent` was reported as `cannot find symbol` inside `Inner`, and go-to-definition returned nothing. This applied to every kind of nested type (inner and static nested classes, enums, records, interfaces) at any depth. Each lookup stopped at the innermost type. Diagnostics, type inference and go-to-definition now search every enclosing type, nearest first, over its whole membership (JLS §6.4.1, §15.12.1).
  - Navigation named a nested class by its package and simple name (`app.Inner` for `app.Child.Inner`), so lookups keyed on the enclosing class of a nested declaration found nothing. `var` inference inside a nested class had the same wrong name for `this` and for unqualified calls.
- **Member Completion Through Wildcard Imports (`hyperion-lsp`)**:
  - With `import java.util.*;`, completion after a variable declared as `Map`, `Set`, `Scanner`, `Iterator`, `Deque` and so on listed the members of an unrelated class with the same simple name (a JDK-internal `Map`, for example) or nothing at all. The same happened for `java.io.*`, `java.nio.file.*`, `java.util.function.*` and `java.util.concurrent.*`. The declared type was looked up in the file's single-type imports only, and then by simple name across the whole index. It is now resolved the way hover and diagnostics resolve a written type name, so on-demand imports, the file's own package and `java.lang` are honoured, and a type of the same package still hides one that is only imported on demand.
- **Enum Constants In `case` Labels (`hyperion-lsp`)**:
  - In a switch over an enum, completion in a `case` label offered about a hundred keywords, snippets and type names and none of the enum's constants. It now offers the constants of the selector's type, in declaration order and without the ones the switch already handles. This covers `case R|`, an empty `case |`, label lists (`case RED, |`), arrow cases and switch expressions, selectors that are fields or calls, and enums from the JDK or a library. A case body and a switch over a `String` or a number complete as before.
- **Go To Implementation On Widely Implemented JDK Types Answers Quickly (`hyperion-lsp`)**:
  - Go-to-implementation on `Comparable`, `Serializable`, `Runnable`, `Throwable` or `Object`, and the subtypes of such a type in the type hierarchy, took from seconds to minutes (61 s for `Serializable` in a one-file project), and edits made meanwhile were not processed until it finished. Every subtype in the JDK was written out as a source file to give it a location, thousands of them. A request now lists all of the project's own subtypes, first, and at most 100 from class files, `java.*` ahead of vendor-internal packages.
- **The Outline Shows `void` And Array Types (`hyperion-lsp`)**:
  - The detail of every `void` method in the document outline read `unknown name()`. Array types lost their brackets (`int[] sizes` was shown as `int sizes`, a `long[]` field as `long`), and generic methods lost their type parameters (`T largest(List<T>)` for `<T extends Comparable<T>> T largest(List<T>)`).
- **An Edit Past The End Of The Text No Longer Freezes The Document (`hyperion-lsp`, `hyperion-workspace`)**:
  - An incremental change whose position lay past the end of its line or past the last line was rejected, and every later edit of that document was then ignored until it was closed and reopened: diagnostics, hover and rename kept answering for the old text. Clients send such positions to mean "the end of the line" and "the end of the file". They are now read that way, as LSP 3.17 specifies for the character and as the reference text document implementation does for the line. A reversed range or a position inside a surrogate pair is still rejected.
- **One Diagnostic Per Syntax Error (`hyperion-lsp`)**:
  - A single unexpected token produced three or four diagnostics on the same range, one for each thing the parser tried while recovering (`Expected IDENT`, `Expected R_PAREN`, `Expected R_BRACE`, ...), and the later ones were misleading. Only the first is reported.
- **Hover Calls A Record A Record (`hyperion-lsp`)**:
  - Hover on a Java record's name was headed `Struct Point`, the protocol's name for the symbol kind records are stored under. It is headed `Record Point`.
- **Exit Status And Unknown Commands Follow The Protocol (`hyperion-lsp`)**:
  - The server exited with status 0 however it stopped. It now exits with 1 unless the client sent `shutdown` first, as LSP 3.17 specifies for `exit`, so a client can tell a requested stop from a server whose connection broke and restart it.
  - `workspace/executeCommand` with a command the server does not have answered `null`, which reads as success. It answers with an error that names the command.
- **The Java Formatter Keeps The Tokens It Was Given (`hyperion-fmt`)**:
  - Formatting deleted spaces that separate two tokens, and the result no longer compiled: `case String t ->` became `case Stringt->`, `o instanceof String s` became `o instanceof Strings`, `List<@Nullable String>` became `List<@NullableString>`, `(final Integer a) ->` became `(finalInteger a) ->`, `do i--; while (i > 0);` became `doi--; while(i > 0);`, and the body of an enum constant lost the space after `@Override`. Arrow cases, `when` guards, type and record patterns, parameter modifiers and annotations, `do`-`while` and enum-constant bodies now print their spacing. As a last line of defence the Java formatter never prints two words with nothing between them.
  - `Outer.this` and `Outer.super.method()` lost their qualifier and were printed as `.this` and `.super.method()`.
  - `static final int A = 1, B = 2;` lost the space after the comma.
- **Comparison Chains And Trailing Comments Stay In Place (`hyperion-fmt`)**:
  - A chain such as `a == X.A || a == X.B || a == X.C` that was broken across lines in the source got blank lines between its operands, and more with every pass.
  - A `//` comment after a field, a method, an import, the package line or the opening brace of a class moved to a line of its own below, where it read as a comment on the next member. It stays on its line. A comment that trails a statement, a call argument or a `case` label is not handled yet.
- **Formatting Keeps CRLF Line Endings (`hyperion-fmt`)**:
  - Formatting a Java file with CRLF line endings rewrote it with LF except inside text blocks, so the file ended up with both. The line ending most of the file uses is kept throughout.
- **Format Selection Works On Whole Lines And On Several Members (`hyperion-fmt`, `hyperion-lsp`)**:
  - Range formatting returned no edits when the selection started at column 0, included the line break, or covered more than one member or statement, which is what selecting whole lines sends. Each member or statement the selection touches is formatted, and nothing else.
  - A selection that ended past the end of a line or of the document was answered with `null`. Such a position is read as the end of the line or of the document, as for edits.
- **Kotlin Unsigned Literals Are One Token (`hyperion-kotlin`)**:
  - `5u`, `0xFFU`, `10UL` and `12uL` were read as a number followed by an identifier. Formatting put a space in them (`val c = 5 u`), `@ValueTags(12uL)` was a syntax error, and the literal was typed `Int` or `Long`. They are one literal, typed `UInt` or `ULong`.
- **Kotlin Syntax That Was Reported As An Error (`hyperion-kotlin`)**:
  - These valid forms produced a parse error, and a file with a parse error is not formatted at all: an unbound callable reference after a prefix operator (`!::value.isInitialized`), a collection literal as a parameter default (`annotation class A(val kinds: Array<String> = [])`), an annotated type parameter (`fun <@Marker T> accept(input: T)`), `suspend` on a parenthesised function type (`suspend (Scope.(suspend () -> Unit) -> Unit)`), and `when` guards (`is String if flag -> 1`).
- **Highlights and diagnostics in large workspaces**
  - Document highlights now search the active file for uses, including constructor calls. Looking up the members of a type uses the index of declarations owned by that type.
  - Editing a method body without changing declarations or imports limits reindexing to direct dependents. A background index update that interrupts diagnostics now triggers a retry for the current edit. An unchanged source scan leaves matching editor buffers alone.
- **Java parsing and diagnostics**
  - Hyperion accepts annotations on array dimensions, varargs and qualified types, explicit constructor type arguments, older array return syntax and module imports. Type lookup supports `import module java.base;`.
  - Compound assignments, shadowed fields, record components, repeated unnamed variables and array constructor references no longer produce spurious errors. The security scanner no longer treats console output as HTML.
- **Navigation and signature help**
  - Definition and references follow explicit `this(...)` and `super(...)` constructor calls. Navigation also handles qualified `Outer.this`, generic fields and members of local and anonymous classes.
  - Signature help highlights the current parameter even inside nested calls, filters inaccessible methods and handles record constructors, enum constants and static imports.
  - Kotlin hover and definition distinguish overloads at call sites and recognize enum entries. Completion inserts a call for member functions, and inlay hints preserve nullable result types.
- **Rename and code actions**
  - Renaming a parameter leaves a shadowed field alone. Rename works in flat Java projects and distinguishes array arguments when resolving overloads. MCP waits for the configured indexing timeout.
  - Java record component renames include field reads, compact constructor reads and accessor calls. Hyperion declines the edit when it could leave an explicit canonical constructor or accessor out of sync. Kotlin rename also declines overloaded functions whose references share a single indexed name.
  - Extract Method preserves array types, checked exceptions and generic parameters. Extract Variable avoids hoisting conditional evaluations. Implement and Override preserve method type parameters and checked exceptions, and qualify imported types when the target file needs them.
- **Java and Kotlin formatting**
  - Java formatting preserves enum separators and stabilizes wrapped constructor calls. Kotlin formatting keeps raw strings intact, including within a selection, and preserves the boundaries of property bodies, jumps, prefix operators and `when` entries. Lambda wrapping, comments, labels and trailing commas stay stable across repeated formatting.
- **Recent JDKs**
  - The bytecode interpreter supports the null check that newer compilers emit for inner class construction. Compiler crash reports stay inside the temporary run directory on JDKs that write them to the system temporary directory.

### Changed

- **Indexing, Diagnostics And Edits Take Fewer Instructions (`hyperion-lsp`, `hyperion-workspace`, `hyperion-bytecode`, `hyperion-security`)**:
  - The symbols and the bytecode taint summaries of each dependency JAR are kept in `hyperion/archives` in the platform cache directory. They used to be derived again for every JAR at every start. An entry is used only while the JAR it was made from is unchanged, and the directory is kept under 1 GiB.
  - Class files are indexed by a reader that decodes only the declarations. Kotlin classes, module descriptors and anything unusual or malformed still go through the general parser.
  - The security scanner looks sinks, sources and sanitizers up by method name, where it compared every call with every pattern, and shares method summaries between the scans of a workspace instead of copying them for each file.
  - Import resolution remembers the inheritance chains, type identities and signature types it has worked out for a file. It used to work out the parameter types of every candidate method again for each call, and copied the names of all `java.lang` classes each time. Inlay hints build the symbol table of a file once, where every call with a lambda argument built it again.
  - The JDK cache has a new format and is rebuilt on the first start.

## 0.8.5

### Fixed

- **No Compiler Files Left In The Project (`hyperion-lsp`, `hyperion-dap`, `hyperion-layout`)**:
  - When `javac` crashes, it writes its arguments to `javac.<timestamp>.args` in its working directory. Hyperion started `javac` and `kotlinc` in its own working directory, which is the project, so every crashing compile left one of these files in the repository. An annotation processor on the class path is a common cause of the crash. The compilers behind `hyperion.runTest`, `hyperion.runImpactedTests` (test watch), `hyperion.run` and Hot Code Replace now run in the temporary directory of that run, which is removed afterwards. A JVM crash log (`hs_err_pid<pid>.log`) lands there too.
  - Every path a compiler receives (sources, class path, source path) is made absolute first, so a path relative to the project keeps its meaning. `hyperion_layout::absolute_path` and `absolute_class_path` hold that rule.
  - The MCP `debug_start` tool compiled a Java file outside any Gradle or Maven project into the file's own directory, leaving a `.class` file per class next to the source. The classes now go to a directory under the system's temporary directory. Classes the file uses are still found next to it.

### Changed

- **Compiler Output Without The Dump Notice (`hyperion-layout`)**:
  - The compiler output shown for a failed run or Hot Code Replace leaves out the `printing javac parameters to: ...` line. The file it points at is removed with the run. The stack trace of the crash is still shown.

## 0.8.4

### Fixed

- **Inherited Members Shadow Enclosing-Class Members (`hyperion-semantics`, `hyperion-lsp`)**:
  - Fixed unqualified name lookup in inner classes checking the enclosing class's members before the inner class's inherited ones. In `class Outer { int value; class Inner extends Base { ... value ... } }`, `value` now resolves to `Base.value` (JLS §6.4.1, §15.12.1) instead of `Outer.value`, for fields and method calls alike. `UnifiedTypeResolver` now checks each class between the use site and the lexical match for an inherited member of that name, so go-to-definition and every other consumer of the shared Java semantic model see the right declaration.
  - Applied the same order to Kotlin go-to-definition for `inner class` implicit receivers (`inner class Inner : Base() { ... run() }` → `Base.run`).
  - Private superclass members, which are not inherited, still leave the enclosing class's member in scope; locals and the inner class's own declarations still shadow both.

## 0.8.3

### Fixed

- **Reliable Repeated Attach Debugging (`hyperion-dap`)**:
  - Updated `handle_disconnect` in attach mode (`self.child.is_none()`) to send JDWP `VirtualMachine.Exit(143)` when `terminateDebuggee` is true (default) or `VirtualMachine.Resume` when false before closing the socket, preventing attached Gradle/Maven test JVMs from staying suspended or holding debug ports/locks across repeated debug runs.
  - Exited cleanly after `server::run` returns on `disconnect` instead of blocking on `tokio::io::stdin()`'s background reader thread when the client keeps stdin open while waiting for adapter exit.
- **Clean Stack Traces & Variable Lists (`hyperion-dap`)**:
  - Added DAP `presentationHint: "subtle"` classification to `StackFrame` (`handle_stack_trace` and historical `capture_trace_snapshot` traces) for JDK, JUnit, Gradle, Maven, reflection, proxy, and external dependency frames so editors can collapse noisy runner boilerplate by default.
  - Filtered compiler- and instrumentation-generated synthetic locals (`$i$*`, `$$*`, `$jacoco*`, `$SwitchMap$*`, `$assertionsDisabled*`, `$completion`, `$continuation`, `$result`) and synthetic object fields in `handle_variables` / `expand_fields`.
- **Maven Precompiled Test Execution (`hyperion-lsp`)**:
  - Fixed `find_module_project_with_cache_in` in `run_executor` to detect Maven vs Gradle build roots via `hyperion_layout::detect_build_tool` instead of hardcoding `ProjectKind::Gradle`.
  - Extended `conventional_source_roots` in `run_executor::source_output_layout` to recognize and verify Maven's `target/classes` and `target/test-classes` alongside Gradle's `build/classes/<lang>/<set>`, enabling fast precompiled `hyperion.runTest` execution on Maven projects.

## 0.8.2

### Fixed

- **Cross-Language Java/Kotlin Override Resolution & Rename (`hyperion-workspace`, `hyperion-lsp`)**:
  - Canonicalized Kotlin JVM parameter types in `usage_resolution` (`String` → `java.lang.String`, `Any` → `java.lang.Object`, nullable primitives → boxed `java.lang.*`, collections, arrays, and erased generics) and resolved unqualified declaration types in `effective_method_candidates` so Kotlin overrides cleanly shadow their overridden Java interface/superclass methods instead of producing ambiguous exact matches.
  - Restores full bidirectional Java ↔ Kotlin override rename (`rename_cross_language_java_interface_and_kotlin_override_both_directions`).
- **Unqualified Same-Class Calls With Expression Arguments (`hyperion-workspace`)**:
  - Inferred promoted primitive/numeric types for arithmetic, unary, parenthesized, and assignment argument expressions in `usage_extractor::signature_inference` and added single-applicable-overload fallback in `usage_resolution::resolve_only_possible_method`, fixing missed unqualified call sites in `ChangeSignature` and reference queries (e.g. `finalPrice(unit, qty, 10 * round)`).
- **Hover Javadoc Cleanup (`hyperion-lsp`)**:
  - Stripped trailing `*/` from single-line Javadoc comments in `hover::documentation` so hover popups no longer leak closing comment delimiters.
- **Completion After Type Names (`hyperion-lsp`)**:
  - Suppressed expression postfix templates (`.for`, `.fori`, etc.) when completing static members after a type name in `completion::provider`, preventing receiver-spanning template edits from interfering with live prefix narrowing.
- **Concise HCR & Maven Diagnostics (`hyperion-dap`, `hyperion-lsp`)**:
  - Shortened the Hot Code Replace stale-frame note in `hyperion-dap` to `(paused frame is stale: use restartFrame)` so it fits cleanly on a single status/console line.
  - Surfaced the concrete Maven model-gap reason (e.g. `build plugins are not modeled`) in `maven_integration` warnings instead of a generic fallback message.

## 0.8.1

### Fixed

- **Fast, Honest Impacted Tests on Framework-Backed Projects (`hyperion-lsp`)**:
  - Scoped JUnit metadata scanning in `run_executor::test_runner` to the target class and its nested classes (`root_internal$*`) instead of scanning every dependency JAR class on the classpath.
  - Added `requires_jvm_framework_reason` fast-skip detection for Spring (`@SpringBootTest`, `@WebMvcTest`, `@WebFluxTest`, `WebTestClient`, `MockMvc`), Mockito, Quarkus, Micronaut, Testcontainers, MockWebServer, WireMock, Dropwizard testing, `@RunWith`, and Groovy/Spock tests — classifying them as `needs_jvm` in single-digit milliseconds instead of loading hundreds of dependency JARs into the in-process VM.
  - Updated `hyperion.verifyChange` and `hyperion_verify_change` to report honest `proofBadge` summaries (`✓ Verified (static) · 0 errors · N impacted test(s) need JVM`) when impacted tests require an external JVM.
  - Passed sibling `src/main/java` via `-sourcepath` during single-file `javac` test compilation so pure JUnit tests run inside the in-process VM even before `mvn compile` / `gradle compileJava` has been run.
- **Orders-of-Magnitude Faster Cross-Language `textDocument/references` (`hyperion-workspace`)**:
  - Enabled the `file_lexical_identifiers` prefilter in `current_usage` for Kotlin, Groovy, and Scala with sound guards for JVM bean accessor properties (`getFoo`/`setFoo`/`isFoo` ↔ `foo`) and language convention callables (`invoke`, `get`/`set`, `iterator`, `plus`, `apply`, `update`, etc.), cutting multi-hundred-file Groovy/Kotlin reference searches from multi-second timeouts to tens/hundreds of milliseconds.
- **Kotlin Navigation, Multiplatform Scopes & Completion (`hyperion-lsp`)**:
  - Fixed Kotlin dotted import go-to-definition (`import pkg.Outer.Inner`) to run before member-access heuristics, resolve the qualified prefix under the cursor, and prefer `Type` definitions ahead of callables/values.
  - Updated Gradle `source_roots` to discover Kotlin Multiplatform and custom source sets (`src/<set>/<lang>`, e.g. `commonMain`, `commonJvmAndroid`, `jvmMain`, `jvmTest`) and kept sibling workspace main roots visible when unsupported Gradle plugins leave the inter-module dependency graph incomplete.
  - Fixed Kotlin completion in `completion::context` and `completion::provider` where Kotlin `SyntaxNode`s were mistakenly cast to Java `SyntaxKind`s (returning 0 items in Kotlin files).
- **External JAR Type Hover & Navigation in Annotations and Static Expressions (`hyperion-lsp`)**:
  - Extended `resolve_external_type_definition_at_position` to bind external types referenced via `NAME_EXPR`, `FIELD_ACCESS_EXPR`, `IMPORT_DECL`, and `QUALIFIED_NAME` inside annotation arguments (such as `@ResponseStatus(HttpStatus.CREATED)`).
- **Groovy `documentSymbol` & Spock `CodeLens` (`hyperion-groovy`, `hyperion-lsp`)**:
  - Implemented `GroovyHandler::document_symbols` with hierarchical nesting and enabled Groovy in `handle_code_lens` with Spock `Specification` class and quoted feature-method (`def "feature name"()`) Run Test lenses.
  - Added brace-aware recovery in `LspSymbolExtractor` for Spock quoted feature methods and `@CompileStatic` classes containing Groovy slashy regex literals (`/\d+\.\d+/`).
- **Java Redundant `public` Inspection on Inner Classes Inside Interfaces (`hyperion-lsp`)**:
  - Fixed `check_redundant_public_on_interface` in `inspections::style_checks` to verify the nearest enclosing type declaration is the interface itself, eliminating false-positive hints on `public` methods of nested classes and anonymous classes declared inside interfaces.
- **DAP `runtimeInfo` Schema & CLI Flags (`hyperion-dap`)**:
  - Emitted a `"threads"` summary array alongside `"loadedClasses"`, `"threadCount"`, `"contendedThreads"`, and `"deadlocks"` in DAP `runtimeInfo` responses for compatibility with editor/agent consumers.
  - Added `--version`/`-V` and `--help`/`-h` CLI handling to `hyperion-dap` before entering the stdio adapter loop.

## 0.8.0

### Added

- **Sub-100ms Continuous TDD Loop & Live Test CodeLens (`hyperion-lsp`)**:
  - Added `live_test` impacted-test discovery (`WorkspaceIndex` reverse-usage BFS + direct `@Test` scan + `*Test` mirror fallback) backed by Hyperion's in-process Rust bytecode VM (`hyperion-eval`).
  - Added standard LSP `workspace/executeCommand` `hyperion.runImpactedTests` and MCP tool `hyperion_run_impacted_tests`, returning per-test status, timing (`durationMs`), file URI, and 0-based line numbers so editors can render inline test decorations.
  - Added `LiveTestCache` annotating `textDocument/codeLens` test lenses with live `✓ 3ms` / `✗ failed` status badges and refreshing lenses automatically after test runs.
- **Flight-Recorder & Time-Travel Execution Traces (`hyperion-dap`, `hyperion-lsp`)**:
  - Added automatic stop-snapshot ring buffer (`ExecutionTrace`, up to 512 stops) capturing call stacks, local variables, and variable-change deltas (`Changed Since Previous Stop`) on every JDWP stop and pause.
  - Advertised standard DAP `supportsStepBack: true` and implemented `stepBack`, `reverseContinue`, forward trace scrubbing in `next`/`stepIn`, historical `stackTrace`/`scopes`/`variables`/`evaluate` inspection, and additive `executionTrace` (`list`, `goto`, `clear`, `summary`).
  - Exposed `step_back` / `reverse_continue` in `hyperion_debug_step` and added MCP tool `hyperion_debug_trace` plus trace summary metadata in `hyperion_debug_state`.
- **Runtime-Enriched Static Intelligence (`hyperion-dap`, `hyperion-lsp`)**:
  - Added additive DAP `runtimeInfo` querying live JVM loaded classes (`VirtualMachine.AllClassesWithGeneric`), thread contention, deadlock cycles, and trace depth.
  - Added MCP tool `hyperion_debug_runtime_info` and wired active JVM runtime telemetry directly into `hyperion_verify_change`.
- **Closed-Loop Proof-Carrying Verification (`hyperion-lsp`)**:
  - Added LSP command `hyperion.verifyChange` and MCP tool `hyperion_verify_change` running diagnostics, security scanning, impacted VM tests, and live JVM deadlock/class checks in one atomic pass, returning a structured proof report and `proofBadge`.
- **Interactive Change Signature Inspect Mode (`hyperion-lsp`)**:
  - Extended `hyperion.changeSignature` (`workspace/executeCommand`) with `"action": "inspect"` returning structured Java/Kotlin method signature metadata (name, return type, parameters, varargs, Kotlin default expressions, and resolved call-site count) for native interactive editor UIs.
- **Pure-Rust Structured Debug Decompiler (`hyperion-bytecode`, `hyperion-dap`)**:
  - Added `hyperion_bytecode::stub::decompile_class_for_debug` rendering private fields, method signatures, `LineNumberTable` source-line markers, `LocalVariableTable` variable names, and readable decoded bytecode instructions, wired into `hyperion-dap` virtual `source` resolution ahead of `javap` fallback.

## 0.7.0

### Added

- **Field Watchpoints (`dataBreakpoints`) & Run-to-Cursor (`hyperion-jdwp`, `hyperion-dap`, `hyperion-lsp`)**:
  - Implemented JDWP `FieldAccess` (event kind `20`), `FieldModification` (event kind `21`), `FieldOnly` (`9`), and `InstanceOnly` (`11`) event request modifiers, plus extended `VirtualMachine.CapabilitiesNew` inspection (`canWatchFieldAccess`, `canWatchFieldModification`, `canGetOwnedMonitorInfo`, `canGetCurrentContendedMonitor`).
  - Added standard DAP `dataBreakpointInfo` and `setDataBreakpoints` (`supportsDataBreakpoints: true`) supporting `read`, `write`, and `readWrite` watchpoints on instance fields (scoped to a specific object or class-wide) and static fields, with optional `condition` and `hitCondition` expressions and `"data breakpoint"` stop descriptions showing the new field value.
  - Added MCP tool `hyperion_debug_watchpoint` (`add`, `remove`, `clear`, `list`) and `action: "run_to_cursor"` on `hyperion_debug_step` (one-shot temporary breakpoint + continue + automatic cleanup).
- **Step Into JDK & Dependency Sources (`hyperion-dap`)**:
  - Implemented standard DAP `source` request and virtual `sourceReference` allocation for frames whose source is not on disk: resolves sources from `$JAVA_HOME/lib/src.zip` (Java 9+ modular layout & legacy layout) and companion `*-sources.jar` archives on the classpath/Gradle/Maven caches, falling back to an on-the-fly JVM bytecode disassembler stub (`// Disassembled bytecode...`) when no source archive is installed.
- **Kotlin Change Method Signature & Cross-Language Java ↔ Kotlin Refactoring (`hyperion-refactor`, `hyperion-workspace`, `hyperion-lsp`)**:
  - Extended `ChangeSignatureRefactoring` to parse and rewrite Kotlin function declarations (`SignatureLanguage::Kotlin`, modifiers, generics, extension receivers, `vararg`, default value expressions `default_expr`, implicit `Unit` return type insertion) and Kotlin call sites (named arguments with rename/drop/reorder preservation, trailing lambdas `foo { ... }` / `foo(a) { ... }`, and explicit type arguments).
  - Normalized Kotlin `SymbolKind::FUNCTION` parameter types (`Int`/`Long`/`Boolean`/`Char`/`Any`/nullable/primitive arrays) to their JVM signatures in `hyperion-workspace` usage resolution so Java call sites targeting Kotlin functions are resolved and updated alongside Kotlin call sites.
  - Wired Kotlin Change Method Signature code actions (`Remove parameter`, `Swap parameter`, info action) into `textDocument/codeAction`, `workspace/executeCommand` (`hyperion.changeSignature`), and `hyperion_change_signature` MCP tool.
- **Live JVM Thread State & Deadlock Inspector (`hyperion-jdwp`, `hyperion-dap`, `hyperion-lsp`)**:
  - Implemented JDWP `ThreadReference.Status`, `OwnedMonitors`, and `CurrentContendedMonitor` queries and enriched DAP `threads` responses with live thread `status` (`RUNNING`, `SLEEPING`, `MONITOR`, `WAIT`, `ZOMBIE`), `suspended`, `contendedMonitor`, `ownedMonitorsCount`, `deadlocked`, and top-level `deadlocks` cycle graphs (Tarjan/DFS wait-for cycle detection).
  - Surfaced `deadlocks` and `watchpoints` in `hyperion_debug_state` and step/start MCP snapshots.

### Fixed

- **`hyperion-dap` `stackTrace` pagination (`ThreadReference.Frames`)**: Always fetch remaining frames with JDWP `length = -1` and slice to `levels` in Rust so DAP clients passing `levels` larger than the current stack depth never trigger JDWP `INVALID_LENGTH`.

## 0.6.0

### Added

- **Drop Frame (`restartFrame`), Pause, Smart Step Into, & Method Return Values (`hyperion-jdwp`, `hyperion-dap`)**:
  - Implemented JDWP `StackFrame.PopFrames`, `VirtualMachine.Suspend` / `ThreadReference.Suspend`, and `MethodExitWithReturnValue` (event kind `42`, JDWP 1.6+).
  - Added standard DAP `restartFrame` (`supportsRestartFrame: true`, `canRestart` per stack frame), `pause`, `stepInTargets` + `stepIn(targetId)` (Smart Step Into), and `<return value>` entries in Locals after stepping out of a method.
  - Added `activeFrameObsolete` hints to `redefineClasses` responses when Hot Code Replace modifies the class of the currently paused frame, and guarded `Method.LineTable` / `Method.VariableTableWithGeneric` against obsolete method IDs after class redefinition (preventing HotSpot `libjdwp` `JVMTI_ERROR_INVALID_METHODID` aborts).
- **Live Debugger Loop over Headless MCP (`hyperion-lsp mcp`)**:
  - Exposed 8 new MCP tools (`hyperion_debug_start`, `hyperion_debug_stop`, `hyperion_debug_state`, `hyperion_debug_breakpoint`, `hyperion_debug_step`, `hyperion_debug_eval`, `hyperion_debug_set_variable`, `hyperion_debug_reload`) backed by an in-process `hyperion-dap` session over `tokio::io::duplex`, supporting `file`-based auto launch resolution, conditional breakpoints/logpoints, expression evaluation, variable mutation, Hot Code Replace, and `restart_frame` drop-frame re-entry.
- **Executable Change Method Signature Refactoring (`hyperion-refactor`, `hyperion-lsp`)**:
  - Added overload-safe `ChangeSignatureRefactoring::compute_all_edits_for_usages` that only rewrites call sites resolved to the targeted overload while preserving sibling overloads.
  - Added parameter quick-refactor code actions (Remove parameter, Swap parameter left/right), `workspace/executeCommand` (`hyperion.changeSignature`), and MCP tool `hyperion_change_signature` (preview by default with `apply: true` to execute across the workspace).

## 0.5.0

### Added

- **Source-driven & auto-discovery Hot Code Replace (`hyperion-dap`)**:
  - Extended DAP `redefineClasses` to accept `sourceFiles` (`.java` / `.kt`
    paths) and optional `classpath`, automatically compiling saved sources into
    a temporary output directory (`javac -g` / `kotlinc`) and hot-swapping all
    emitted classes (including nested/lambda `$` classes) into the live JVM.
  - Added zero-argument `{}` auto-discovery in `redefineClasses`: discovers
    `.class` files modified since session start / last HCR, or falls back to
    compiling modified `.java`/`.kt` sources under `projectRoot`, returning a
    human-readable `message` alongside `changedClasses` and `notLoadedClasses`.
  - Added optional `classpath` field to DAP `attach` arguments so attached
    debug sessions (such as test runs) carry full project dependencies for
    source-driven Hot Code Replace.
  - Added live JVM integration tests covering direct `sourceFiles` compilation
    and zero-arg `{}` auto-discovery HCR.
- **Auto Hot Code Replace on save in VS Code (`editors/vscode`)**:
  - Added `hyperion.debug.autoHotCodeReplace` (enabled by default) and an
    `onDidSaveTextDocument` hook that automatically compiles and hot-swaps
    saved Java/Kotlin files into active Hyperion debug sessions.
  - Updated `hyperion.hotCodeReplace` to read both `changedClasses` and
    `reloadedClasses` and documented `classpath` in the `attach` debug schema.

## 0.4.0

### Added

- **Pro-grade built-in DAP/JDWP debugger (`hyperion-jdwp`, `hyperion-dap`)**:
  - Implemented standard DAP `setVariable` (`supportsSetVariable: true`) across
    local variables, instance fields, static fields, and array elements for
    primitives, boxed types, `String`, and `null` via JDWP
    `StackFrame.SetValues`, `ObjectReference.SetValues`, `ClassType.SetValues`,
    and `ArrayReference.SetValues`.
  - Implemented JVM Hot Code Replace (`supportsRedefineClasses: true`, DAP
    `redefineClasses` request) backed by JDWP `VirtualMachine.CapabilitiesNew`
    and `VirtualMachine.RedefineClasses`, automatically scanning modified
    `.class` files and rebinding affected breakpoints with `breakpoint` events.
  - Polished logpoints (`{expr}` interpolation with `{{`/`}}` escapes and
    quoted-brace handling) and hit-count conditions (`N`, `==`, `>=`, `>`, `%`),
    with live JVM integration tests covering variable mutation, Hot Code
    Replace, hit conditions, and logpoints.
- **Zero-JVM JUnit Runner v2 & `kotlin.test` (`hyperion-bytecode`, `hyperion-lsp`)**:
  - Extended `hyperion-bytecode`'s in-process test runner with JUnit 5
    `@ParameterizedTest` (`@ValueSource`, `@CsvSource`, `@NullSource`,
    `@EmptySource`, `@NullAndEmptySource`), `@RepeatedTest`, `@DisplayName`,
    `Assumptions` (`assumeTrue`/`assumeFalse`/`assumingThat`), JUnit 4
    `@Test(expected = ...)` and `Assume`, and native `kotlin.test`
    (`kotlin.test.AssertionsKt` / `Asserter`) execution.
  - Upgraded `workspace/executeCommand` for `hyperion.runTest` to return a
    structured JSON test-results envelope (`className`, `total`, `passed`,
    `failed`, `skipped`, `summary`, `tests[]` with per-test status, duration,
    failure class/message, stack trace, and stdout/stderr) for editor Test
    Explorers.
- **Kotlin structural rewrites & generic collection pipeline inference (`hyperion-kotlin`, `hyperion-semantics`, `hyperion-lsp`)**:
  - Added lossless CST-based bidirectional Kotlin `refactor.rewrite` code
    actions: `if` ↔ `when`, `if` ↔ safe-call/Elvis (`?.` / `?:`), string
    concatenation ↔ string template, and trailing lambda out-of / into
    parentheses.
  - Broadened Kotlin stdlib signatures and generic inference across `Iterable`,
    `Set`, `MutableList`, `Sequence`, and `Map` pipelines (`filterNotNull`,
    `mapNotNull`, `mapIndexed`, `flatten`, `fold`, `zip`, `partition`,
    `associate`, `mapValues`, `mapKeys`, `filterValues`, `sumOf`, infix `to`,
    `Elvis`, `Pair`/`Triple`/`Map.Entry` properties, and destructured
    `{ (k, v) -> ... }` lambda parameters).
- **Hardened Java inline refactorings (`hyperion-lsp`)**:
  - Enabled **Inline Variable** from both declaration and usage sites, guarding
    against mutations of initializer-referenced variables between declaration
    and last usage, multi-declarator statements, `for` loop headers, and bare
    array initializers.
  - Enabled **Inline Method** from both declaration and unqualified call sites,
    adding recursion/arity guards, single-statement `private void` inlining,
    and safe declaration removal (retaining the declaration when qualified
    calls or `::method` references exist).
- **First-class editor integrations (`editors/vscode`, `editors/nvim`, `docs/editor-integration.md`)**:
  - VS Code: registered Kotlin for breakpoints and the Hyperion debugger, added
    a native `vscode.tests.createTestController` wired to `hyperion.runTest`,
    and added the `Hyperion: Hot Code Replace (Reload Classes)` command.
  - Neovim (`hyperion.nvim`): added `:Hyperion test [method]` (with output
    buffer logging and failure quickfix population) and `:Hyperion hcr` for
    active `nvim-dap` sessions.

## 0.3.0

### Added

- **Idiomatic Kotlin scope functions, named arguments, extension hover & `data class` synthesis (`hyperion-lsp`, `hyperion-semantics`, `hyperion-workspace`)**:
  - Added receiver and parameter type inference for Kotlin scope functions
    (`let`, `also`, `apply`, `run`, `with`, `takeIf`, `takeUnless`) and
    stdlib builder lambdas (`buildString`, `buildList`, `buildSet`, `buildMap`),
    driving implicit `this` / `it` member completion and receiver chains.
  - Added hover signatures for Kotlin extension functions and properties across
    local, imported, and workspace declarations.
  - Added named-argument completion (`paramName = `) inside Kotlin call
    argument lists (skipping already-supplied arguments and respecting
    positional counts).
  - Synthesized `data class` `copy(...)` and `component1()`..`componentN()`
    members and wired destructuring declaration inference (`val (a, b) = pair`)
    into Kotlin completion and hover.
- **Zero-JVM in-process JUnit test runner (`hyperion-bytecode`, `hyperion-lsp`, MCP `hyperion_run_test`)**:
  - Added native JUnit 5 (`org.junit.jupiter.api.Assertions`) and JUnit 4
    (`org.junit.Assert`) assertion shims plus full test lifecycle execution
    (`@BeforeAll` / `@BeforeClass`, `@BeforeEach` / `@Before`, `@Test`,
    `@AfterEach` / `@After`, `@AfterAll` / `@AfterClass`, `@Disabled` /
    `@Ignore`) inside `hyperion-bytecode`'s in-process JVM bytecode VM.
  - Enabled `"▶ Run Test"` and `"▶ Run Tests"` code lenses on `@Test` methods
    and test classes, wired `workspace/executeCommand` for `hyperion.runTest`,
    and added the `hyperion_run_test` MCP tool (bringing the MCP server to 17
    tools).
- **Cross-language Java ↔ Kotlin override rename, Kotlin save-time organize imports & `"Create function"` quick fix (`hyperion-workspace`, `hyperion-lsp`)**:
  - Extended method rename across Java and Kotlin inheritance hierarchies in
    both directions: renaming an interface or base method renames overriding
    methods and call sites across both Java and Kotlin files, and renaming an
    override walks up to the root declaration and updates the whole family
    atomically.
  - Wired `textDocument/willSaveWaitUntil` for Kotlin files so
    `organizeImportsOnSave` sorts/groups imports and prunes provably unused
    imports (`KT-UNUSED-IMPORT`) without false positives.
  - Added the `"Create function '<name>'"` quick fix for unresolved bare
    Kotlin calls with inferred parameter names/types and clean insertion inside
    the enclosing class or file.
- **Java 21 structural rewrite refactorings (`hyperion-lsp`)**:
  - Added lossless CST-based `refactor.rewrite` code actions for Java:
    expression lambda ↔ block lambda (void-consumer aware), `switch` statement
    ↔ Java 21 `switch` expression (merging fall-through labels, `return` /
    assignment / local-var targets, and `yield` blocks), ternary `?:` ↔
    `if / else`, and **Invert `'if'` condition** with smart relational and
    negation simplification.

## 0.2.4

### Added

- **Flow-sensitive Kotlin smart casts (`hyperion-kotlin`, `hyperion-semantics`, `hyperion-lsp`)**:
  - Added CST-level flow-sensitive smart-cast analysis for `if`/`else` branches
    (block and single-expression), early-exit guards (`if (x == null) return`,
    `if (x !is T) throw`, De Morgan `&&`/`||`), Elvis guards (`x ?: return`),
    contract checks (`requireNotNull(x)`, `checkNotNull(x)`), `when` `is Type`
    branches, and bare-assignment invalidation.
  - Wired flow-sensitive smart casts into `KotlinTypeChecker` (preserving
    declared types with stripped nullability on null-only narrowing) and
    `KotlinMemberAccessCompletionGenerator` so narrowed types drive dot
    completion directly.
- **Native Kotlin postfix completion (`hyperion-lsp`)**:
  - Added 19 idiomatic Kotlin postfix templates (`.val`, `.var`, `.for`,
    `.fori`, `.if`, `.else`, `.when`, `.null`, `.nn`, `.notnull`, `.return`,
    `.throw`, `.not`, `.par`, `.sout`, `.println`, `.try`, `.while`, `.with`)
    emitting semicolon-free Kotlin syntax with Kotlin documentation previews.
- **100% Kotlin inspection quick-fix coverage & semantic refactorings (`textDocument/codeAction`)**:
  - Added quick fixes for `KT-UNUSED-IMPORT` (`Remove unused import`),
    `KT-UNUSED-VARIABLE` (`Remove unused variable` for pure `val` initializers
    plus `Rename to '_<name>'`), and `KT-UNREACHABLE-CODE` (`Remove unreachable
    code`), giving all 6 `KT-*` inspections one-click fixes.
  - Added Kotlin **Inline Variable** (`refactor.inline`), **Inline Function**
    for `private`/local single-expression or single-`return` helpers
    (`refactor.inline`), and **Convert to expression body / Convert to block
    body** (`refactor.rewrite`) with precedence-aware parenthesization and
    explicit `: Unit` preservation.

### Fixed

- **Kotlin bare `return` parsing (`hyperion-kotlin`)**:
  - Stopped bare `return` followed by a newline from absorbing the next line's
    expression as its return value, fixing early-exit guard parsing and
    unreachable-code boundaries.
- **Postfix completion no longer shadows real members (`hyperion-lsp`)**:
  - Merged postfix templates after regular completion results with low sort
    priority (`zzz_postfix_*`) instead of returning early, so real member
    completions like `list.first()` and `list.forEach` are never hidden.
- **Server E2E formatting test (`hyperion-lsp`)**:
  - Updated `binary_formatting_formats_java_and_declines_unsafe_or_unsupported_input`
    to verify native Kotlin formatting and malformed-Kotlin fail-closed
    behavior alongside Java and unsupported languages (Scala).

## 0.2.3

### Added

- **Native Kotlin CST formatter (`hyperion-fmt`, `hyperion-lsp`, MCP `hyperion_format`)**:
  - Added lossless, comment/KDoc/raw-string-preserving Kotlin formatting in
    `hyperion-fmt` targeting official Kotlin / `ktfmt` style (width-aware
    parameter/call wrapping, classes, blocks, `when` expressions, lambdas,
    annotations, modifiers, and idempotent formatting).
  - Enabled `textDocument/formatting`, `textDocument/rangeFormatting`,
    `hyperion-fmt` CLI (`.kt`/`.kts`), and MCP `hyperion_format` for Kotlin
    alongside Java.
- **Kotlin nullability & `when`-exhaustiveness diagnostics + one-click quick fixes**:
  - Added two zero-false-positive Kotlin nullability inspections:
    `KT-UNNECESSARY-SAFE-CALL` (`?.` on provably non-null receivers) and
    `KT-UNNECESSARY-NOT-NULL-ASSERTION` (`!!` on provably non-null receivers),
    bringing the native Kotlin inspection registry to 6 rules.
  - Upgraded Kotlin `when`-exhaustiveness checking with brace/paren-depth
    safety, object/enum branch pattern matching, package/import FQN resolution,
    same-file `sealed class`/`sealed interface`/`enum class` coverage, local
    `val`/`var` type tracking, and structured `Diagnostic.data` payloads.
  - Added one-click Kotlin quick fixes in `textDocument/codeAction` for
    `nullable-type-mismatch` (replace `.` with `?.` or `!!.`),
    `non-exhaustive-when` (add remaining branches with `is`/value syntax or add
    `else`), `KT-UNNECESSARY-SAFE-CALL`, `KT-UNNECESSARY-NOT-NULL-ASSERTION`,
    and `KT-REDUNDANT-EXPLICIT-TYPE`.
- **Semantic Kotlin extract refactorings (`textDocument/codeAction`)**:
  - Added CST + scope/dataflow-backed **Extract Variable** and **Extract
    Function** (`refactor.extract`) for Kotlin with expression and
    statement-slice extraction, typed live-in parameter inference, single
    live-out return inference, `suspend` preservation, and control-flow escape
    checks.

## 0.2.2

### Added

- **Semantic Java refactorings unlocked (`textDocument/codeAction`)**:
  - Enabled CST + scope/dataflow-backed **Extract Variable** (`refactor.extract`)
    and **Extract Method** (`refactor.extract`), replacing the previous disabled
    stubs.
  - Infers expression/return types, captures live free variables as typed method
    parameters, respects `static` enclosing methods, rejects non-extractable
    selections cleanly, and preserves indentation.
- **Kotlin member generation (`textDocument/codeAction`)**:
  - Added **"Implement missing members"** (`source.generate.implement`) and
    **"Override inherited methods"** (`source.generate.override`) for Kotlin
    classes and `object` declarations, resolving inherited methods across both
    Kotlin and Java supertypes (including cross-package imports and generic type
    arguments).
  - Maps Java parameter/return types to idiomatic Kotlin (`Int`, `Any`,
    `vararg`, `IntArray`, `Array<T>`, omitted `Unit`), generates
    `TODO("Not yet implemented")` / `super.<method>(...)` stubs, respects
    `abstract` and `sealed` classes, and inserts `{ ... }` blocks for bodyless
    classes (`class Impl : Greeter`).
- **Closed-loop MCP JVM agent engine (`hyperion-lsp mcp`, 12 -> 16 tools)**:
  - `hyperion_code_actions`: inspect, resolve, and optionally `apply: true` LSP
    quick fixes, refactors, and source actions with live diagnostics attached.
  - `hyperion_security_fix`: plan, apply, and optionally re-scan (`verify: true`)
    deterministic compiler-safe security autofixes.
  - `hyperion_type_hierarchy`: walk Java and Kotlin `supertypes` / `subtypes`
    recursively by file position or symbol `query`.
  - `hyperion_run_main`: run a Java `main(String[])` entrypoint inside
    Hyperion's zero-JVM in-process bytecode VM with timeout enforcement and
    captured stdout/stderr.

### Fixed

- `hyperion-kotlin` symbol extraction now marks bodyless Kotlin interface member
  functions as `abstract`, enabling accurate abstract member detection for
  diagnostics and code generation.

## 0.2.1

### Added

- **In-editor compiler-safe security quick-fixes** (`textDocument/codeAction`):
  - Bridges `hyperion-security::autofix` into LSP code actions for both Java
    and Kotlin buffers, preferring deterministic compiler-safe edits over
    heuristic templates and attaching matching `hyperion-security` diagnostics.
  - Supports cross-file template XSS quick fixes: clicking a Thymeleaf
    (`th:utext` -> `th:text`) or FreeMarker (`?no_esc` removal) XSS diagnostic
    in a Java/Kotlin controller offers a one-click edit directly in the linked
    template file.
  - Adds deterministic quick fix for `NoOpPasswordEncoder.getInstance()` ->
    `BCryptPasswordEncoder` (Java and Kotlin).
- **Kotlin editor parity (`hyperion-lsp`)**:
  - Native Kotlin `textDocument/codeAction`: auto-import unresolved types
    (including cross-language Java types), batch `"Add all missing imports"`,
    and `source.organizeImports` (deduplicate, prune redundant same-package /
    default imports, merge unambiguous missing imports, and sort).
  - Native Kotlin CST `textDocument/foldingRange` (imports, KDoc/block
    comments, classes/objects/interfaces, blocks, `when`, lambdas, and
    multiline raw strings).
  - Native Kotlin CST `textDocument/documentLink` for URLs in comments and KDoc.
  - Native Kotlin `"▶ Run"` `textDocument/codeLens` for top-level `fun main`,
    `@file:JvmName`, and `@JvmStatic` object/companion `main` functions.
  - Method-level Kotlin `textDocument/implementation`: jumping from a Kotlin
    interface or abstract/open member function declaration resolves concrete
    overriding methods across transitive Kotlin and Java subtypes with arity
    matching (available in both LSP and MCP `hyperion_implementations`).

### Fixed

- `import_candidates` now honors Kotlin's default-public and `internal`
  visibility so idiomatic Kotlin types without an explicit `public` modifier
  appear in auto-import quick fixes across both Kotlin and Java buffers.

## 0.2.0

### Added

- **Native MCP server** (`hyperion-lsp mcp`): exposes Hyperion's workspace
  intelligence, navigation, diagnostics, formatting, and security scanner over
  the Model Context Protocol.
- **Native Kotlin & Spring/Ktor SAST** (`hyperion-security` +
  `hyperion-lsp scan`):
  - Full Kotlin taint analysis and security rule parity alongside Java,
    including Spring MVC/WebFlux, Ktor routes, Thymeleaf/FreeMarker templates,
    Spring Security policies, and a unified Java/Kotlin semantic index.
  - JVM bytecode taint summary engine with transitive JAR sink discovery.
  - Auto-classpath JAR discovery, OSV advisory database integration,
    call-graph/bytecode reachable-CVE analysis, and compiler-safe autofixes.
  - Improved Java SAST flow sensitivity, precision, and recall, backed by an
    OWASP BenchmarkJava v1.2 harness and a 63-case Java+Kotlin benchmark suite.
- **Live workspace-aware SAST in the LSP**:
  - Background workspace security hydration during startup (templates,
    `application*.properties`/YAML, logging configs, Spring Security policies,
    semantic index, and cross-file method summaries) with incremental updates on
    `textDocument/didSave` and `workspace/didChangeWatchedFiles`.
  - Cross-file `sink_location` entries (e.g., template `th:utext` lines) are
    surfaced in LSP `DiagnosticRelatedInformation`.
  - Strict JVM-gated template indexing and dynamic file watching: non-JVM HTML
    projects index and watch zero `.html` files, and polyglot monorepos scope
    template watchers to discovered JVM module roots using LSP 3.17
    `RelativePattern` when supported by the client.
  - Sends `workspace/codeLens/refresh` when startup libraries settle (guarded
    by client capability).
- **LSP 3.17 capabilities** (statically advertised in `initialize`):
  - `textDocument/typeDefinition`
  - `textDocument/selectionRange` (Rowan CST ancestry for Java/Kotlin, balanced
    delimiter fallback for Groovy/Scala)
  - `textDocument/semanticTokens/range`
  - `completionItem/resolve` (lazy Javadoc/KDoc hydration from workspace and
    external sources)
  - `workspace/didChangeWorkspaceFolders`

### Changed

- Relicensed the core server and crates to `AGPL-3.0-only` (with a commercial
  license option), while editor client plugins (`editors/vscode`,
  `editors/nvim`) are dual-licensed under `MIT OR Apache-2.0`.

### Fixed

- Hardened parsing, type inference, semantics, bytecode/JAR caching, JDWP/DAP
  decoding, formatting, refactoring, workspace indexing, and LSP UTF-8/diff
  handling across the workspace.
- In a multi-project Gradle build, each project's classpath now has the
  versions Gradle would resolve. Hyperion's offline model is checked against
  real Gradle on a set of small builds, and these differences were fixed:
  - A project that depends on another project is resolved together with that
    project's `api` declarations (for compiling) and its `implementation` and
    `runtimeOnly` declarations (for running). Before, it received the other
    project's resolved jars, so it could compile against a version that only
    the other project's runtime needed.
  - The compile, runtime, test compile and test runtime classpaths are each
    resolved separately. A version conflict on one no longer raises a version
    on another.
  - The root project no longer receives the dependencies of every subproject,
    and the dependencies inside its `subprojects { }` and `project(':x') { }`
    blocks.
  - `if (name == 'app') { ... }` inside `subprojects { }` applies to the
    matching projects only. Conditions on the project's name or path are
    evaluated; other conditions still count both branches.
  - `project(':app') { ... }` blocks in the root build file configure that
    project.
  - A subproject without a build file gets the root's `subprojects { }`
    configuration instead of a copy of the root's classpath.
  - The projects inside an included build (`includeBuild`) get classpaths of
    their own.
  - A plugin declared with `apply false` is no longer treated as applied, so
    `id 'org.springframework.boot' version '3.5.0' apply false` no longer
    imports the Spring Boot BOM.
  - Version catalog entries written as `{ group = "...", name = "..." }` and
    rich versions (`strictly`, `require`, `prefer`) are read. A strict version
    holds against higher transitive versions, as does `"g:a:1.0!!"`.
- Convention plugins written as build scripts are applied: a project with
  `plugins { id("demo.java-conventions") }` gets the dependencies of
  `buildSrc/src/main/kotlin/demo.java-conventions.gradle.kts`, or of the same
  script in an included build such as `build-logic`. Before, every project of
  such a build missed those dependencies.
- More Gradle dependency syntax is read: map notation
  (`api group: 'g', name: 'a', version: '1.0'`), `project(path: ':x')`,
  `dependencies { constraints { ... } }`, `enforcedPlatform(...)`,
  `resolutionStrategy.force` and excludes on a whole configuration. A
  constraint sets a version without adding the dependency.
- `annotationProcessor` dependencies are no longer on the compile classpath, so
  a processor's classes are not offered in completion or accepted in imports.
- Each Groovy build file is executed once while reading the build, not twice.
- A Kotlin build file that applies a Groovy script with
  `apply(from = "...")` now reads the libraries that script defines. A
  commented-out `apply from:` line is no longer read.
- The projects of one Gradle build share the POMs they read, so a shared BOM
  is parsed once per refresh, not once per project.
- Reading a Gradle build no longer crashes on a `build.gradle.kts` with a
  non-ASCII character in a particular position, or on deeply nested string
  templates.
- In a Maven build, each module's classpath now has the jars Maven would
  resolve. Hyperion's offline model is checked against real Maven on a set of
  small builds, and these differences were fixed:
  - When a module and its parent both import a BOM, the module's BOM wins, as
    in Maven. Before, the parent's BOM decided the version. Libraries' POMs
    follow the same rule.
  - When a parent manages a version with a property such as
    `${jackson.version}`, a child that sets the property gets its own value.
  - A property set by an active profile applies to dependency versions.
  - Dependencies of build plugins are no longer on the classpath. A
    `<packaging>`, `<module>` or `<properties>` inside a plugin's
    configuration no longer changes the project.
  - `<scope>${some.scope}</scope>` uses the property's value, also when the
    property is defined later in the POM or in the parent.
  - The scope and exclusions in `<dependencyManagement>` apply to transitive
    dependencies too. A dependency managed as `test` is no longer on the main
    classpath.
  - When a child writes a parent's dependency with a property, such as
    `<groupId>${project.groupId}</groupId>`, it replaces the parent's
    declaration instead of adding a second one.
  - An empty element such as `<suffix/>` defines an empty property, and
    `<relativePath/>` stops the lookup of `../pom.xml`.
  - A version written as CDATA or split by a comment is read whole.
  - In profile activation, `!` negates a property, JDK or OS condition, and a
    JDK range such as `(,1.8]` compares version numbers.
  - When `../pom.xml` is not the declared parent, the parent is read from the
    repository. Before, the module's model could not be built.
- Reading POMs is bounded. A property that expands itself many times stays
  unresolved, and coordinates with `..` or a path separator are never joined
  onto a cache path.
- The Java version for profile activation is detected once, instead of
  starting `java -version` for every parent POM.

## 0.1.5

### Fixed

- In a multi-project Gradle build, imports of library classes no longer show
  "cannot find symbol" when the dependency comes from the root build. A
  subproject now gets:
  - the root's `gradle/libs.versions.toml`, including `[plugins]` aliases
    used as `alias(libs.plugins.x)`,
  - the dependencies, plugins and repositories of the root's
    `subprojects { }` and `allprojects { }` blocks,
  - the root's `gradle.properties` and `ext` properties.
- Versionless dependencies now take their versions from
  `dependencyManagement { imports { mavenBom ... } }`, for transitive
  dependencies too, with the last import winning. Before, Hyperion could pick
  the newest version in the local cache, such as a different Spring Boot major
  version.
- An included build (`includeBuild`) no longer inherits the including build's
  configuration.
- A Gradle workspace no longer receives diagnostics for a `pom.xml` that does
  not exist. Deleting a `pom.xml` clears its dependency diagnostics.
- Changes made by other tools (git checkout, file moves) now reach the index
  when the project folder is opened through a symlink.
- On macOS, moving or deleting a file shortly after it was created now
  updates the index. Before, its old path could stay indexed, so imports of
  its classes still resolved and the next move could not be planned.

## 0.1.4

### Fixed

- Editors now receive a diagnostic report for the current document version
  even when an edit leaves the errors unchanged or the file is still clean.
  Previously, an editor that discarded a late report could keep showing a
  fixed syntax error or miss a real one until another edit.
- Kotlin now marks the unmatched opening parenthesis in an expression such as
  `val count = (1 + 2`.

## 0.1.3

### Changed

- **A finding about a class or a method marks its name, not the whole
  declaration.** Security findings such as "IDOR review required" or
  "insufficient logging" reported the class or method as their range, so an
  editor underlined every line of it, up to a few hundred. Any other finding
  that runs over several lines marks its first line. Hover and code actions
  for such a finding answer on the marked range only, no longer everywhere
  inside the class.
- The "should be managed with try-with-resources" warning is reported only
  for a resource that is opened in a method and neither closed there nor
  handed to anyone else. It used to fire for every local of an
  `AutoCloseable` type: every `Stream` pipeline, `ByteArrayOutputStream`,
  `StringWriter` and `ExecutorService`. A resource that is returned, stored,
  passed to a method or constructor, or closed with `close()` is not
  reported. A stream from `Files.lines`, `list`, `walk` or `find` still is.
  The warning marks the variable's name.

### Fixed

- **A file opened at startup showed errors that were not there.** For the
  first seconds of a session, until the JDK and the build's dependencies were
  loaded, every open file got errors such as "cannot find symbol: List" for
  `java.util` and library types, and then lost them again. Diagnostics that
  need those libraries now wait for them. Until then a file shows its syntax
  errors only, and the full set arrives once the JDK and the dependencies have
  loaded, or have failed to. If a build tool hangs, analysis starts after
  three minutes anyway.
- **A logger used in `catch (Exception e)` was reported as possibly null.**
  `log.error(…)` in a handler got "Variable 'log' may be null when
  dereferenced" whenever the `try` block also used `log`. A value of unknown
  nullness is no longer assumed null because dereferencing it could have
  thrown.
- The resource warning skipped a variable whenever any `finally` block in the
  file mentioned its name next to a close call, so one closed stream named
  `in` hid every leaked `in` in the file.
- `Math.random()` inside a string or text block, such as a JavaScript snippet
  the Java code serves, was reported as an insecure random number generator.
- The missing-`@Override` warning marked the 20 bytes after the start of the
  method, which is its Javadoc when it has one. It marks the method name.
- The empty-catch warning marks `catch (…)`, not the clause and its block.

## 0.1.2

### Changed

- A library source opened through go-to-definition is a file named after its
  class (`…/ConcurrentHashMap.java`), not after a 64-character digest, so the
  editor's tab, status line and reference list are readable.
- Server logs older than a week are removed from the log directory at
  startup. Every start used to leave `hyperion-lsp-<pid>.log` behind for good.

### Fixed

- **Hover showed popups with nothing in them.** White space, keywords, empty
  lines and string literals answered "Symbol", and a call that could not be
  resolved answered "Identifier / Method call" followed by its own name. These
  now have no hover. Declarations still describe themselves.
- **Hover on a method called on a lambda parameter** (`user -> user.getName()`)
  found nothing when the parameter had no written type, and a use of such a
  parameter showed `<unknown> user`. Both now use the type inferred from the
  functional interface.

- Library sources opened through go-to-definition (an entry of a `-sources`
  jar or the JDK's `src.zip`, or a stub rendered from a class file) are no
  longer analysed. They used to fill the editor's problem list with warnings
  such as "Parameter 'value' is never used" for code the user cannot change.

## 0.1.1

### Fixed

- **Find references returned nothing for overloaded methods.** A call whose
  argument types could not all be inferred (a method call or a concatenation
  as an argument is enough) made the whole query fail whenever the method had
  another overload with the same number of parameters, and the editor showed
  "no references". References and call hierarchy now list such calls; exact
  queries used by refactorings still refuse them. A call with a different
  number of arguments than the overload no longer counts as ambiguous at all.
- **Find references on a variable passed as an argument** dropped the
  variable's declaration and every use that was not itself a call argument.
- Find references answers "still indexing, try again" instead of an empty
  list when the index is busy.
- **Inlay hints: unqualified calls had no parameter names.** `label("tea", 3)`
  inside the class that declares `label` got no hints; only `Shop.label(...)`
  and calls through a variable did.
- Inlay hints no longer show `arg0:`, `arg1:` for library methods compiled
  without parameter names (most of the JDK). Curated names are used where
  known, otherwise the argument is left alone.
- An inlay-hint range ending past the last line (how several editors say "the
  whole file" when the file has no trailing newline) returned no hints. Window
  ranges are now clamped to the document.

- Workspace discovery and source reads stay stable across file updates.
- Maven profiles are resolved with per-POM activation and override rules.
- Java `switch` expressions take their type from every correctly scoped
  `yield`.

### Performance

- Find references and the usage pass of indexing looked up the members of a
  JDK or library class by scanning every declaration of that library for each
  call (about 340,000 for the JDK). Members of library classes are now cached
  like those of workspace classes. On Apache Kafka (6,300 Java files), from a
  cold start, indexing finishes in 28 s instead of 3 min, and reference
  searches that took 8-37 s take 0.6-7 s (the slowest being a method named
  `close`, which over 1,300 files mention).
- The parallel reference scan no longer measures and frees cache entries
  while holding its cache lock.
- Inlay hints for a whole file built the file's symbol table again for every
  method call, re-read the line table for every hint and re-opened the JDK
  module archive for every call into the JDK. A 9,500-line file went from
  6.9 s to 1.4 s, while producing 875 hints instead of 486 (the unqualified
  calls above); for the same 486 hints it took 0.4 s.

## 0.1.0 — initial public release

- Java and Kotlin language server with completion, hover, navigation, rename,
  diagnostics, and semantic highlighting; Kotlin support remains partial.
- Gradle and Maven project modeling with offline dependency-cache resolution
  and an optional build-tool classpath query.
- JVM launch descriptions and a DAP/JDWP debugger for Java and Kotlin.
- Java formatting, refactoring support, and experimental security diagnostics.
- Prebuilt binaries for Linux and macOS (GitHub Releases, shell installer,
  Homebrew tap), source-build instructions, a VS Code extension and a Neovim
  plugin.
