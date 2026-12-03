'use strict';
/*
 * The Console's Software line and the update dialog, lifted out of
 * rdadmin.html and run against the DOM shim in ./dom.js: what the line says,
 * who gets the buttons, which builds are offered, and that installing sends
 * what routes/software.rs accepts, only once everything it asks for is there.
 *
 * Run by `cargo test` via tests/panel.rs, or directly:
 *
 *     node --test tests/panel
 */

const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const { createDocument } = require('./dom');

const PAGE = path.join(__dirname, '..', '..', 'private', 'rdadmin.html');
const MARK_START = '/* --------------------------------------------------------- Software */';
const MARK_END = '/* --------------------------------------------------------- Performance */';

const html = fs.readFileSync(PAGE, 'utf8');
const start = html.indexOf(MARK_START);
const end = html.indexOf(MARK_END);
assert.ok(start >= 0 && end > start, `could not find the Software block in ${PAGE}`);
const source = html.slice(start, end);

const IDS = {
    line: [['div', 'softwareLine', { hidden: true }], ['span', 'softwareVersion'], ['span', 'softwareSummary'],
           ['button', 'softwareUpdateButton', { hidden: true }], ['button', 'softwareCancelPending', { hidden: true }],
           ['span', 'softwareError']],
    dialog: [['div', 'softwareOverlay'], ['p', 'softwareIntro'], ['select', 'softwareBuild'], ['input', 'softwareSnapshots'],
             ['p', 'softwareChecking'], ['div', 'softwareDetails', { hidden: true }], ['dl', 'softwareFacts'],
             ['div', 'softwareConflictsBox', { hidden: true }], ['p', 'softwareConflictsText'], ['ul', 'softwareConflicts'],
             ['input', 'softwareIgnoreConflicts'], ['input', 'softwareWhenRestart', { checked: true }],
             ['input', 'softwareWhenNow'], ['small', 'softwareWhenHint'], ['input', 'softwarePassword'],
             ['p', 'softwareDialogError'], ['button', 'softwareCancel'], ['button', 'softwareInstall', { disabled: true }]],
};

function buildPage() {
    const doc = createDocument();
    for (const group of Object.values(IDS)) {
        const parent = doc.createElement('div');
        doc.body.appendChild(parent);
        for (const [tag, id, extra] of group) {
            const node = doc.createElement(tag);
            node.id = id;
            Object.assign(node, extra || {});
            parent.appendChild(node);
        }
    }
    return doc;
}

const json = (body, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

function setup(routes, { permissions = null, confirm = true } = {}) {
    const doc = buildPage();
    const sent = [];
    const timers = [];
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        JSON, Array, Object, String, Number, Math, Promise, Error, Date,
        setTimeout: (fn, ms) => { timers.push({ fn, ms }); return timers.length; },
        clearTimeout: () => {},
        canAccess: (p) => permissions === null || permissions.includes(p),
        formatWhen: (iso) => `when(${iso})`,
        askConfirm: async () => confirm,
        fetch: async (url, init = {}) => {
            sent.push({ url, init });
            const key = `${init.method || 'GET'} ${url}`;
            const reply = routes[key];
            if (!reply) throw new Error(`unexpected ${key}`);
            return typeof reply === 'function' ? reply(init) : reply;
        },
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    return { doc, sent, timers, run: (code) => vm.runInContext(code, ctx), el: (id) => doc.getElementById(id) };
}

const current = { version: '1.0.1-8ec9529', minecraft: '1.21.1', loader: 'neoforge', loader_version: '21.1.192',
                  sha1: 'a'.repeat(40), sha256: '1'.repeat(64), size: 7378283 };
const older = { version: '1.0.0-3457560', minecraft: '1.21.1', loader: 'neoforge', loader_version: '21.1.117',
                sha1: 'b'.repeat(40), sha256: '2'.repeat(64), size: 6443417, replaced_at: '2026-12-01T10:00:00Z' };
const snapshot = { version: '1.0.2-SNAPSHOT-a3e2991', minecraft: '1.21.1', loader: 'neoforge', loader_version: '21.1.264',
                   sha1: 'c'.repeat(40), sha256: '3'.repeat(64), size: 10663347 };
const overview = (extra = {}) => json(Object.assign({
    current, problem: null, expected: { minecraft: '1.21.1', loader: 'neoforge' }, pending: null, job: null,
    backups: [older], season_end_queued: false, next_restart: '2026-12-04T02:00:00Z',
}, extra));
const builds = json({ minecraft: '1.21.1', loader: 'neoforge', builds: [
    { name: snapshot.version, stable: false, published: '2026-10-24T23:17:42Z', sha1: snapshot.sha1, current: false, on_hand: false },
    { name: current.version, stable: true, published: '2025-07-16T16:26:53Z', sha1: current.sha1, current: true, on_hand: false },
] });

test('everyone watching the console sees the version; only software.update gets the button', async () => {
    const { el, run } = setup({ 'GET /api/admin/software': overview() }, { permissions: ['console.view'] });
    await run('loadSoftware()');
    assert.equal(el('softwareLine').hidden, false);
    assert.equal(el('softwareVersion').textContent, 'Arclight 1.0.1-8ec9529');
    assert.match(el('softwareSummary').textContent, /NeoForge 21\.1\.192, Minecraft 1\.21\.1/);
    assert.equal(el('softwareUpdateButton').hidden, true);

    const admin = setup({ 'GET /api/admin/software': overview() });
    await admin.run('loadSoftware()');
    assert.equal(admin.el('softwareUpdateButton').hidden, false);
});

test('a queued update says when, by whom, and can be called off', async () => {
    const pending = { sha1: snapshot.sha1, version: snapshot.version, queued_by: 'bako', queued_at: '2026-12-03T12:00:00Z' };
    const { el, run, sent } = setup({
        'GET /api/admin/software': overview({ pending, season_end_queued: true }),
        'DELETE /api/admin/software/pending': json({ pending: null }),
    });
    await run('loadSoftware()');
    const text = el('softwareSummary').textContent;
    assert.match(text, /1\.0\.2-SNAPSHOT-a3e2991 will be installed at the next restart \(when\(2026-12-04T02:00:00Z\)\), queued by bako/);
    assert.match(text, /ends the season, so it waits/);
    assert.equal(el('softwareCancelPending').hidden, false);
    await run('cancelPendingSoftware()');
    const del = sent.find(s => s.init.method === 'DELETE');
    assert.equal(del.init.headers['X-RD-Panel'], '1');
});

test('an update under way shows its stage and keeps the line polling', async () => {
    const job = { state: 'running', stage: 'wait', stage_label: 'Waiting for the server to come up', to: snapshot.version, by: 'bako' };
    const { el, run, timers } = setup({ 'GET /api/admin/software': overview({ job }) });
    await run('loadSoftware()');
    assert.match(el('softwareSummary').textContent, /updating to Arclight 1\.0\.2-SNAPSHOT-a3e2991: Waiting for the server/);
    assert.equal(el('softwareUpdateButton').disabled, true);
    assert.equal(timers.length, 1, 'polls again while it runs');
});

test('a failed update is shown as an error', async () => {
    const job = { state: 'failed', to: snapshot.version, by: 'bako', error: 'The server couldn’t be stopped',
                  finished_at: new Date().toISOString() };
    const { el, run } = setup({ 'GET /api/admin/software': overview({ job }) });
    await run('loadSoftware()');
    assert.match(el('softwareError').textContent, /update to Arclight 1\.0\.2-SNAPSHOT-a3e2991 failed: The server couldn/);
});

test('the dialog offers stable builds and rollbacks; snapshots only on request', async () => {
    const { el, run } = setup({ 'GET /api/admin/software': overview(), 'GET /api/admin/software/builds': builds });
    await run('loadSoftware()');
    await run('openSoftwareDialog()');
    const values = () => el('softwareBuild').querySelectorAll('option').map(o => o.value);
    assert.deepEqual(values(), ['', older.sha1, current.sha1]);
    const running = el('softwareBuild').querySelectorAll('option').find(o => o.value === current.sha1);
    assert.equal(running.disabled, true, "what runs now can't be picked");
    el('softwareSnapshots').checked = true;
    await run('renderBuildOptions()');
    assert.deepEqual(values(), ['', older.sha1, snapshot.sha1, current.sha1]);
});

test('installing waits for a password, and for "anyway" when mods would break', async () => {
    const conflicts = [{ file: 'create-1.21.1-6.0.6.jar', name: 'Create', needs: '[21.1.152,)' }];
    const { el, run, sent } = setup({
        'GET /api/admin/software': overview(),
        'GET /api/admin/software/builds': builds,
        'POST /api/admin/software/check': json({ build: older, current, origin: 'backup', conflicts, problem: null }),
        'POST /api/admin/software/install': json({ pending: { sha1: older.sha1, version: older.version } }),
    });
    await run('loadSoftware()');
    await run('openSoftwareDialog()');
    el('softwareBuild').value = older.sha1;
    await run('checkSelectedBuild()');

    const check = sent.find(s => s.url === '/api/admin/software/check');
    assert.deepEqual(JSON.parse(check.init.body), { sha1: older.sha1 });
    assert.equal(check.init.headers['X-RD-Panel'], '1');
    assert.equal(el('softwareDetails').hidden, false);
    assert.match(el('softwareFacts').textContent, /21\.1\.192 → 21\.1\.117/);
    assert.equal(el('softwareConflictsBox').hidden, false);
    assert.match(el('softwareConflicts').textContent, /Create \(create-1\.21\.1-6\.0\.6\.jar\) needs \[21\.1\.152,\)/);
    assert.equal(el('softwareInstall').textContent, 'Roll back at the next restart');

    const install = el('softwareInstall');
    el('softwarePassword').value = 'hunter2';
    await run('updateSoftwareInstall()');
    assert.equal(install.disabled, true, 'still blocked by the conflicting mod');
    el('softwareIgnoreConflicts').checked = true;
    await run('updateSoftwareInstall()');
    assert.equal(install.disabled, false);

    await run('installSoftware()');
    const sentInstall = sent.find(s => s.url === '/api/admin/software/install');
    assert.deepEqual(JSON.parse(sentInstall.init.body),
        { sha1: older.sha1, when: 'restart', password: 'hunter2', ignore_conflicts: true });
    assert.equal(sentInstall.init.headers['X-RD-Panel'], '1');
    assert.equal(el('softwareOverlay').classList.contains('open'), false, 'closed once accepted');
    assert.equal(el('softwarePassword').value, '', 'the password is not kept');
});

test('a build that cannot be installed says why and offers no install', async () => {
    const { el, run } = setup({
        'GET /api/admin/software': overview(),
        'GET /api/admin/software/builds': builds,
        'POST /api/admin/software/check': json({ build: snapshot, current, origin: 'download', conflicts: [],
                                                 problem: 'Arclight x is for Minecraft 1.21.11, but the server runs 1.21.1.' }),
    });
    await run('loadSoftware()');
    await run('openSoftwareDialog()');
    el('softwareBuild').value = snapshot.sha1;
    el('softwarePassword').value = 'hunter2';
    await run('checkSelectedBuild()');
    assert.match(el('softwareDialogError').textContent, /Minecraft 1\.21\.11/);
    assert.equal(el('softwareInstall').disabled, true);
});

test('a refused install keeps the dialog open with the reason', async () => {
    const { el, run } = setup({
        'GET /api/admin/software': overview(),
        'GET /api/admin/software/builds': builds,
        'POST /api/admin/software/check': json({ build: snapshot, current, origin: 'download', conflicts: [], problem: null }),
        'POST /api/admin/software/install': json({ error: 'That password is not right.' }, 401),
    });
    await run('loadSoftware()');
    await run('openSoftwareDialog()');
    el('softwareBuild').value = snapshot.sha1;
    await run('checkSelectedBuild()');
    el('softwarePassword').value = 'wrong';
    el('softwareWhenNow').checked = true;
    el('softwareWhenRestart').checked = false;
    await run('updateSoftwareInstall()');
    assert.equal(el('softwareInstall').textContent, 'Install now (restarts the server)');
    await run('installSoftware()');
    assert.match(el('softwareDialogError').textContent, /password is not right/);
    assert.equal(el('softwareOverlay').classList.contains('open'), true);
    assert.equal(el('softwareInstall').disabled, false);
});
