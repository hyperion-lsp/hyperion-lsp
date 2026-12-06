// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as vscode from 'vscode';
import {
    LanguageClient,
    LanguageClientOptions,
    ServerOptions,
    TransportKind
} from 'vscode-languageclient/node';
import { execFileText, resolveBinaryPath } from './binary';

let client: LanguageClient | undefined;

/**
 * Resolves the `hyperion-lsp` binary and launches it with the `dap`
 * subcommand (see `hyperion-lsp/src/main.rs`'s `Commands::Dap` arm, which
 * runs `hyperion_dap::server::run` over stdio) whenever a `hyperion`-type
 * debug session is started.
 *
 * Reuses the same binary resolution as the language client so debugging
 * respects `hyperion.serverPath` and falls back to `PATH`/bundled binary
 * the same way.
 */
class HyperionDebugAdapterDescriptorFactory implements vscode.DebugAdapterDescriptorFactory {
    constructor(
        private readonly outputChannel: vscode.OutputChannel
    ) {}

    async createDebugAdapterDescriptor(
        _session: vscode.DebugSession,
        _executable: vscode.DebugAdapterExecutable | undefined
    ): Promise<vscode.DebugAdapterDescriptor> {
        const config = vscode.workspace.getConfiguration('hyperion');
        const serverPath = await resolveBinaryPath(config.get<string>('serverPath'));

        if (!serverPath) {
            const message =
                'Hyperion debugger: hyperion-lsp binary not found. Build it from source, ' +
                'put it on PATH, or configure hyperion.serverPath.';
            this.outputChannel.appendLine(`ERROR: ${message}`);
            throw new Error(message);
        }

        this.outputChannel.appendLine(`Starting Hyperion DAP server: "${serverPath}" dap`);
        return new vscode.DebugAdapterExecutable(serverPath, ['dap']);
    }
}

export async function activate(context: vscode.ExtensionContext) {
    const outputChannel = vscode.window.createOutputChannel('Hyperion LSP');
    outputChannel.appendLine('Hyperion LSP extension activating...');

    context.subscriptions.push(
        vscode.debug.registerDebugAdapterDescriptorFactory(
            'hyperion',
            new HyperionDebugAdapterDescriptorFactory(outputChannel)
        )
    );

    context.subscriptions.push(
        vscode.commands.registerCommand('hyperion.hotCodeReplace', async () => {
            const session = vscode.debug.activeDebugSession;
            if (!session || session.type !== 'hyperion') {
                vscode.window.showWarningMessage(
                    'Hyperion Hot Code Replace requires an active Hyperion debug session.'
                );
                return;
            }
            try {
                const response = await session.customRequest('redefineClasses', {});
                const reloaded: string[] = Array.isArray(response?.changedClasses)
                    ? response.changedClasses
                    : Array.isArray(response?.reloadedClasses)
                        ? response.reloadedClasses
                        : [];
                const message = response?.message ??
                    (reloaded.length > 0
                        ? `Hot Code Replace reloaded ${reloaded.length} class(es).`
                        : 'Hot Code Replace: no modified classes found.');
                vscode.window.showInformationMessage(message);
            } catch (error) {
                vscode.window.showErrorMessage(`Hot Code Replace failed: ${error}`);
            }
        })
    );

    context.subscriptions.push(
        vscode.workspace.onDidSaveTextDocument(async (doc) => {
            if (doc.uri.scheme !== 'file') {
                return;
            }
            if (doc.languageId !== 'java' && doc.languageId !== 'kotlin') {
                return;
            }
            const autoHcr = vscode.workspace
                .getConfiguration('hyperion')
                .get<boolean>('debug.autoHotCodeReplace', true);
            if (!autoHcr) {
                return;
            }
            const session = vscode.debug.activeDebugSession;
            if (!session || session.type !== 'hyperion') {
                return;
            }
            try {
                const response = await session.customRequest('redefineClasses', {
                    sourceFiles: [doc.uri.fsPath]
                });
                const reloaded: string[] = Array.isArray(response?.changedClasses)
                    ? response.changedClasses
                    : Array.isArray(response?.reloadedClasses)
                        ? response.reloadedClasses
                        : [];
                if (reloaded.length > 0) {
                    const summary = response?.message ?? `Hot Code Replace reloaded ${reloaded.length} class(es).`;
                    outputChannel.appendLine(`[HCR] ${summary}`);
                    vscode.window.setStatusBarMessage(`Hyperion HCR: ${reloaded.length} class(es) reloaded`, 4000);
                }
            } catch (error) {
                outputChannel.appendLine(`[HCR] Auto Hot Code Replace failed for ${doc.uri.fsPath}: ${error}`);
                vscode.window.setStatusBarMessage(`Hyperion HCR failed (see output)`, 5000);
            }
        })
    );

    const config = vscode.workspace.getConfiguration('hyperion');
    const serverPath = await resolveBinaryPath(config.get<string>('serverPath'));

    if (!serverPath) {
        const message = 'Hyperion LSP binary not found. Build it from source, put it on PATH, or configure hyperion.serverPath.';
        outputChannel.appendLine(`ERROR: ${message}`);
        vscode.window.showErrorMessage(message);
        return;
    }

    outputChannel.appendLine(`Using server path: ${serverPath}`);

    // Check binary version compatibility
    try {
        const versionOutput = await execFileText(serverPath, ['--version']);
        const versionMatch = versionOutput.trim().match(/\d+\.\d+\.\d+/);
        if (versionMatch) {
            const version = versionMatch[0];
            const minVersion = '0.1.0';

            // Simple semver comparison (major.minor.patch)
            const [vMajor, vMinor, vPatch] = version.split('.').map(Number);
            const [minMajor, minMinor, minPatch] = minVersion.split('.').map(Number);

            const isCompatible = vMajor > minMajor ||
                                (vMajor === minMajor && vMinor > minMinor) ||
                                (vMajor === minMajor && vMinor === minMinor && vPatch >= minPatch);

            if (!isCompatible) {
                const message = `Hyperion LSP version ${version} is older than required ${minVersion}. Please update.`;
                outputChannel.appendLine(`WARNING: ${message}`);
                vscode.window.showWarningMessage(message);
            } else {
                outputChannel.appendLine(`Binary version: ${version} (compatible)`);
            }
        }
    } catch (error) {
        outputChannel.appendLine(`Warning: Could not check binary version: ${error}`);
    }

    const serverOptions: ServerOptions = {
        run: {
            command: serverPath,
            transport: TransportKind.stdio
        },
        debug: {
            command: serverPath,
            transport: TransportKind.stdio
        }
    };

    const clientOptions: LanguageClientOptions = {
        documentSelector: [
            { scheme: 'file', language: 'java' },
            { scheme: 'file', language: 'kotlin' }
        ],
        synchronize: {
            fileEvents: vscode.workspace.createFileSystemWatcher('**/*.{java,kt}')
        },
        outputChannel: outputChannel
    };

    client = new LanguageClient(
        'hyperion-lsp',
        'Hyperion LSP',
        serverOptions,
        clientOptions
    );

    try {
        outputChannel.appendLine('Starting language client...');
        await client.start();
        outputChannel.appendLine('Language client started successfully!');
        context.subscriptions.push(client);
        registerTestController(context, client, outputChannel);
    } catch (error) {
        outputChannel.appendLine(`Failed to start language client: ${error}`);
        vscode.window.showErrorMessage(`Hyperion LSP failed to start: ${error}`);
    }
}

interface HyperionTestCaseResult {
    className?: string;
    methodName?: string;
    displayName?: string;
    status?: 'passed' | 'failed' | 'skipped';
    passed?: boolean;
    skipped?: boolean;
    durationMs?: number;
    failureClass?: string;
    failureMessage?: string;
    stackTrace?: string[];
    stdout?: string;
    stderr?: string;
}

interface HyperionTestEnvelope {
    className?: string;
    total?: number;
    passed?: number;
    failed?: number;
    skipped?: number;
    summary?: string;
    tests?: HyperionTestCaseResult[];
}

interface TestMetadata {
    uri: vscode.Uri;
    className: string;
    methodName?: string;
}

const TEST_ANNOTATION_RE = /^\s*@(?:Test|ParameterizedTest|RepeatedTest|TestFactory|TestTemplate)\b/;
const PACKAGE_RE = /^\s*package\s+([\w.]+)/;
const CLASS_RE = /\b(?:class|object)\s+([A-Za-z_][\w]*)/;
const JAVA_METHOD_RE = /\b([A-Za-z_][\w]*)\s*\([^)]*\)\s*(?:throws\b[^{]*)?\{/;
const KOTLIN_METHOD_RE = /\bfun\s+(?:`([^`]+)`|([A-Za-z_][\w]*))\s*\(/;

function parseTestDocument(
    controller: vscode.TestController,
    uri: vscode.Uri,
    text: string,
    metadata: WeakMap<vscode.TestItem, TestMetadata>
): void {
    const lines = text.split(/\r?\n/);
    let pkg = '';
    let className = '';
    let classLine = -1;
    const methods: Array<{ name: string; line: number }> = [];
    let pendingTestAnnotation = false;

    for (let i = 0; i < lines.length; i++) {
        const line = lines[i];
        if (!pkg) {
            const pm = PACKAGE_RE.exec(line);
            if (pm) {
                pkg = pm[1];
                continue;
            }
        }
        if (!className) {
            const cm = CLASS_RE.exec(line);
            if (cm) {
                className = cm[1];
                classLine = i;
                continue;
            }
        }
        if (TEST_ANNOTATION_RE.test(line)) {
            pendingTestAnnotation = true;
            continue;
        }
        if (pendingTestAnnotation) {
            const trimmed = line.trim();
            if (trimmed === '' || trimmed.startsWith('@') || trimmed.startsWith('//')) {
                continue;
            }
            const kt = KOTLIN_METHOD_RE.exec(line);
            const jv = !kt ? JAVA_METHOD_RE.exec(line) : null;
            const name = kt ? (kt[1] ?? kt[2]) : jv ? jv[1] : undefined;
            if (name) {
                methods.push({ name, line: i });
            }
            pendingTestAnnotation = false;
        }
    }

    const fileId = uri.toString();
    if (!className || methods.length === 0) {
        controller.items.delete(fileId);
        return;
    }

    const fqClass = pkg ? `${pkg}.${className}` : className;
    const classItem = controller.createTestItem(fileId, className, uri);
    classItem.range = new vscode.Range(classLine, 0, classLine, lines[classLine]?.length ?? 0);
    metadata.set(classItem, { uri, className: fqClass });

    for (const method of methods) {
        const methodId = `${fileId}#${method.name}`;
        const methodItem = controller.createTestItem(methodId, method.name, uri);
        methodItem.range = new vscode.Range(method.line, 0, method.line, lines[method.line]?.length ?? 0);
        metadata.set(methodItem, { uri, className: fqClass, methodName: method.name });
        classItem.children.add(methodItem);
    }

    controller.items.add(classItem);
}

function registerTestController(
    context: vscode.ExtensionContext,
    languageClient: LanguageClient,
    outputChannel: vscode.OutputChannel
): void {
    const controller = vscode.tests.createTestController('hyperionTests', 'Hyperion Tests');
    const metadata = new WeakMap<vscode.TestItem, TestMetadata>();
    context.subscriptions.push(controller);

    const refreshDocument = (doc: vscode.TextDocument) => {
        if (doc.uri.scheme !== 'file') {
            return;
        }
        if (doc.languageId !== 'java' && doc.languageId !== 'kotlin') {
            return;
        }
        parseTestDocument(controller, doc.uri, doc.getText(), metadata);
    };

    for (const doc of vscode.workspace.textDocuments) {
        refreshDocument(doc);
    }

    context.subscriptions.push(
        vscode.workspace.onDidOpenTextDocument(refreshDocument),
        vscode.workspace.onDidChangeTextDocument(event => refreshDocument(event.document)),
        vscode.workspace.onDidDeleteFiles(event => {
            for (const uri of event.files) {
                controller.items.delete(uri.toString());
            }
        })
    );

    const runHandler = async (
        request: vscode.TestRunRequest,
        token: vscode.CancellationToken
    ) => {
        const run = controller.createTestRun(request);
        const queue: vscode.TestItem[] = [];
        if (request.include) {
            request.include.forEach(item => queue.push(item));
        } else {
            controller.items.forEach(item => queue.push(item));
        }

        for (const item of queue) {
            if (token.isCancellationRequested) {
                break;
            }
            const meta = metadata.get(item);
            if (!meta) {
                continue;
            }

            const targets: vscode.TestItem[] = [];
            if (meta.methodName) {
                targets.push(item);
            } else {
                item.children.forEach(child => targets.push(child));
                if (targets.length === 0) {
                    targets.push(item);
                }
            }
            for (const t of targets) {
                run.started(t);
            }

            try {
                const args: Record<string, string> = {
                    uri: meta.uri.toString(),
                    className: meta.className
                };
                if (meta.methodName) {
                    args.methodName = meta.methodName;
                }
                const raw = await languageClient.sendRequest<HyperionTestEnvelope | null>(
                    'workspace/executeCommand',
                    {
                        command: 'hyperion.runTest',
                        arguments: [args]
                    },
                    token
                );

                const results = Array.isArray(raw?.tests) ? raw!.tests : [];
                if (raw?.summary) {
                    run.appendOutput(`${raw.summary}\r\n`);
                }

                const byMethod = new Map<string, HyperionTestCaseResult[]>();
                for (const res of results) {
                    const key = res.methodName ?? '';
                    const list = byMethod.get(key) ?? [];
                    list.push(res);
                    byMethod.set(key, list);
                }

                for (const target of targets) {
                    const targetMeta = metadata.get(target);
                    const matching = targetMeta?.methodName
                        ? byMethod.get(targetMeta.methodName) ?? []
                        : results;

                    if (matching.length === 0) {
                        if (raw && (raw.failed ?? 0) > 0) {
                            run.failed(target, new vscode.TestMessage(raw.summary ?? 'Test failed'));
                        } else if (raw && (raw.passed ?? 0) > 0) {
                            run.passed(target);
                        } else {
                            run.errored(target, new vscode.TestMessage(raw?.summary ?? 'No test result returned'));
                        }
                        continue;
                    }

                    const totalDuration = matching.reduce((acc, r) => acc + (r.durationMs ?? 0), 0);
                    const failed = matching.find(r => r.status === 'failed' || (!r.passed && !r.skipped));
                    const allSkipped = matching.every(r => r.status === 'skipped' || r.skipped);

                    if (failed) {
                        const detail = [
                            failed.failureClass,
                            failed.failureMessage,
                            ...(failed.stackTrace ?? [])
                        ]
                            .filter(Boolean)
                            .join('\n');
                        run.failed(
                            target,
                            new vscode.TestMessage(detail || 'Test failed'),
                            totalDuration
                        );
                    } else if (allSkipped) {
                        run.skipped(target);
                    } else {
                        run.passed(target, totalDuration);
                    }
                }
            } catch (error) {
                outputChannel.appendLine(`Hyperion test run failed: ${error}`);
                for (const target of targets) {
                    run.errored(target, new vscode.TestMessage(String(error)));
                }
            }
        }

        run.end();
    };

    controller.createRunProfile(
        'Run in Hyperion VM',
        vscode.TestRunProfileKind.Run,
        runHandler,
        true
    );
}

export async function deactivate(): Promise<void> {
    if (client) {
        await client.stop();
    }
}
