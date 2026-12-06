// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: MIT OR Apache-2.0

const assert = require('node:assert/strict');
const { test } = require('node:test');
const manifest = require('../package.json');
const lock = require('../package-lock.json');

test('editor minimum and API types match the locked language client requirement', () => {
    const clientEngine = lock.packages['node_modules/vscode-languageclient'].engines.vscode;
    assert.equal(manifest.engines.vscode, clientEngine);
    assert.equal(manifest.devDependencies['@types/vscode'], clientEngine.slice(1));
    assert.equal(lock.packages['node_modules/@types/vscode'].version, clientEngine.slice(1));
    assert.deepEqual(lock.packages[''].engines, manifest.engines);
    assert.deepEqual(lock.packages[''].devDependencies, manifest.devDependencies);
});

test('Kotlin files have a contributed language matching activation', () => {
    const kotlin = manifest.contributes.languages.find(language => language.id === 'kotlin');
    assert.ok(kotlin, 'clean editor profiles need a Kotlin language association');
    assert.ok(kotlin.extensions.includes('.kt'));
    assert.ok(kotlin.extensions.includes('.kts'));
    assert.ok(manifest.activationEvents.includes(`onLanguage:${kotlin.id}`));
});

test('Hyperion debugger and breakpoints support both Java and Kotlin', () => {
    const bpLanguages = manifest.contributes.breakpoints.map(bp => bp.language);
    assert.ok(bpLanguages.includes('java'));
    assert.ok(bpLanguages.includes('kotlin'));

    const debuggerEntry = manifest.contributes.debuggers.find(d => d.type === 'hyperion');
    assert.ok(debuggerEntry, 'hyperion debugger contribution must exist');
    assert.ok(debuggerEntry.languages.includes('java'));
    assert.ok(debuggerEntry.languages.includes('kotlin'));
});

