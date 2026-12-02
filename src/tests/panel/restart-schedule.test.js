'use strict';
/*
 * The console's daily restart schedule, lifted out of rdadmin.html and run
 * against the DOM shim in ./dom.js: what it says, who can change it, and that
 * it sends the shape the server accepts (console/schedule.rs).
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
const MARK_START = '/* --------------------------------------------------------- Restart Schedule */';
const MARK_END = '/* --------------------------------------------------------- Performance */';

const html = fs.readFileSync(PAGE, 'utf8');
const start = html.indexOf(MARK_START);
const end = html.indexOf(MARK_END);
assert.ok(start >= 0 && end > start, `could not find the Restart Schedule block in ${PAGE}`);
const source = html.slice(start, end);

function buildPage() {
    const doc = createDocument();
    const el = (tag, id, parent = doc.body, extra = {}) => {
        const node = doc.createElement(tag);
        if (id) node.id = id;
        Object.assign(node, extra);
        parent.appendChild(node);
        return node;
    };
    const box = el('div', 'restartSchedule', doc.body, { hidden: true });
    el('span', 'restartScheduleSummary', box);
    el('button', 'restartScheduleEdit', box, { hidden: true });
    const form = el('form', 'restartScheduleForm', box, { hidden: true });
    for (const id of ['restartScheduleEnabled', 'restartScheduleTimes', 'restartScheduleZone']) el('input', id, form);
    el('button', 'restartScheduleCancel', form);
    el('span', 'restartScheduleError', form);
    return doc;
}

const json = (body, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

function setup(fetchImpl, { permissions = null } = {}) {
    const doc = buildPage();
    const sent = [];
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        JSON, Array, Object, String, Number, Math, Promise, Error, Date,
        Intl: { DateTimeFormat: () => ({ resolvedOptions: () => ({ timeZone: 'Europe/Bucharest' }) }) },
        canAccess: (p) => permissions === null || permissions.includes(p),
        formatWhen: (iso) => `when(${iso})`,
        fetch: async (url, init = {}) => { sent.push({ url, init }); return fetchImpl(url, init); },
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    return { doc, sent, run: (code) => vm.runInContext(code, ctx) };
}

const daily = { schedule: { enabled: true, times: ['04:00', '16:00'], timezone: 'Europe/Bucharest' }, next: '2026-12-03T02:00:00Z' };

test('the schedule says when the server restarts, and only console.power can change it', async () => {
    const { doc, run } = setup(() => json(daily), { permissions: ['console.view'] });
    await run('loadRestartSchedule()');
    assert.equal(doc.getElementById('restartSchedule').hidden, false);
    assert.equal(doc.getElementById('restartScheduleSummary').textContent,
        'Restarts daily at 04:00, 16:00 (Europe/Bucharest). Next: when(2026-12-03T02:00:00Z).');
    assert.equal(doc.getElementById('restartScheduleEdit').hidden, true);
});

test('no schedule says so, and a first schedule starts in the person\'s own time zone', async () => {
    const { doc, run } = setup(() => json({ schedule: { enabled: false, times: [], timezone: 'UTC' }, next: null }));
    await run('loadRestartSchedule()');
    assert.equal(doc.getElementById('restartScheduleSummary').textContent, 'No scheduled restarts.');
    assert.equal(doc.getElementById('restartScheduleEdit').hidden, false);
    run('openRestartScheduleForm()');
    assert.equal(doc.getElementById('restartScheduleForm').hidden, false);
    assert.equal(doc.getElementById('restartScheduleZone').value, 'Europe/Bucharest');
});

test('saving sends the times as a list, with the panel header', async () => {
    const { doc, sent, run } = setup((url, init) => init.method === 'PUT'
        ? json({ schedule: JSON.parse(init.body), next: '2026-12-03T02:00:00Z' })
        : json(daily));
    await run('loadRestartSchedule()');
    run('openRestartScheduleForm()');
    assert.equal(doc.getElementById('restartScheduleTimes').value, '04:00, 16:00');
    doc.getElementById('restartScheduleTimes').value = ' 04:00,  10:30 ';
    await run('saveRestartSchedule()');
    const put = sent.find(s => s.init.method === 'PUT');
    assert.equal(put.url, '/api/admin/console/restart-schedule');
    assert.equal(put.init.headers['X-RD-Panel'], '1');
    assert.deepEqual(JSON.parse(put.init.body), { enabled: true, times: ['04:00', '10:30'], timezone: 'Europe/Bucharest' });
    assert.equal(doc.getElementById('restartScheduleForm').hidden, true);
    assert.match(doc.getElementById('restartScheduleSummary').textContent, /04:00, 10:30/);
});

test('a refused schedule keeps the form open with the reason', async () => {
    const { doc, run } = setup((url, init) => init.method === 'PUT'
        ? json({ error: '`Mars/Olympus` isn\'t a time zone' }, 400)
        : json(daily));
    await run('loadRestartSchedule()');
    run('openRestartScheduleForm()');
    await run('saveRestartSchedule()');
    assert.equal(doc.getElementById('restartScheduleForm').hidden, false);
    assert.match(doc.getElementById('restartScheduleError').textContent, /isn't a time zone/);
});
