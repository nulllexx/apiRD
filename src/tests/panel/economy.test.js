'use strict';
/*
 * The console's economy switch, lifted out of rdadmin.html and run against
 * the DOM shim in ./dom.js: what it says, who can switch it, that it asks
 * first, and that it sends what the server accepts (console/economy.rs).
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
const MARK_START = '/* --------------------------------------------------------- Economy */';
const MARK_END = '/* --------------------------------------------------------- Performance */';

const html = fs.readFileSync(PAGE, 'utf8');
const start = html.indexOf(MARK_START);
const end = html.indexOf(MARK_END);
assert.ok(start >= 0 && end > start, `could not find the Economy block in ${PAGE}`);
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
    const box = el('div', 'economyToggle', doc.body, { hidden: true });
    el('span', 'economyState', box);
    el('span', 'economySummary', box);
    el('button', 'economySwitch', box, { hidden: true });
    el('span', 'economyError', box);
    return doc;
}

const json = (body, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

function setup(fetchImpl, { permissions = null, confirm = true } = {}) {
    const doc = buildPage();
    const sent = [];
    const asked = [];
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        JSON, Array, Object, String, Number, Math, Promise, Error, Date,
        canAccess: (p) => permissions === null || permissions.includes(p),
        formatWhen: (iso) => `when(${iso})`,
        askConfirm: async (opts) => { asked.push(opts); return confirm; },
        fetch: async (url, init = {}) => { sent.push({ url, init }); return fetchImpl(url, init); },
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    return { doc, sent, asked, run: (code) => vm.runInContext(code, ctx) };
}

const off = { enabled: false };
const on = { enabled: true, changed_by: 'bako', changed_at: '2026-12-03T12:00:00Z' };

test('everyone who watches the console sees the state; only economy.manage gets the button', async () => {
    const { doc, run } = setup(() => json(off), { permissions: ['console.view'] });
    await run('loadEconomy()');
    assert.equal(doc.getElementById('economyToggle').hidden, false);
    assert.equal(doc.getElementById('economyState').textContent, 'Off');
    assert.match(doc.getElementById('economySummary').textContent, /closed/);
    assert.equal(doc.getElementById('economySwitch').hidden, true);
});

test('says who switched it last', async () => {
    const { doc, run } = setup(() => json(on));
    await run('loadEconomy()');
    assert.equal(doc.getElementById('economyState').textContent, 'On');
    assert.match(doc.getElementById('economySummary').textContent, /Switched by bako when\(2026-12-03T12:00:00Z\)\./);
    assert.equal(doc.getElementById('economySwitch').hidden, false);
    assert.equal(doc.getElementById('economySwitch').textContent, 'Turn off');
});

test('switching asks first, then sends the flipped value with the panel header', async () => {
    const { doc, sent, asked, run } = setup((url, init) => init.method === 'PUT'
        ? json({ ...JSON.parse(init.body), changed_by: 'bako', changed_at: '2026-12-03T12:01:00Z' })
        : json(on));
    await run('loadEconomy()');
    await run('switchEconomy()');
    assert.equal(asked.length, 1);
    assert.equal(asked[0].danger, true, 'turning it off is the risky direction');
    const put = sent.find(s => s.init.method === 'PUT');
    assert.equal(put.url, '/api/admin/console/economy');
    assert.equal(put.init.headers['X-RD-Panel'], '1');
    assert.deepEqual(JSON.parse(put.init.body), { enabled: false });
    assert.equal(doc.getElementById('economyState').textContent, 'Off');
    assert.equal(doc.getElementById('economySwitch').textContent, 'Turn on');
});

test('cancelling sends nothing; a refusal keeps the old state and shows why', async () => {
    const cancelled = setup(() => json(off), { confirm: false });
    await cancelled.run('loadEconomy()');
    await cancelled.run('switchEconomy()');
    assert.equal(cancelled.sent.filter(s => s.init.method === 'PUT').length, 0);

    const { doc, run } = setup((url, init) => init.method === 'PUT'
        ? json({ error: 'Missing permission: economy.manage' }, 403)
        : json(off));
    await run('loadEconomy()');
    await run('switchEconomy()');
    assert.equal(doc.getElementById('economyState').textContent, 'Off');
    assert.match(doc.getElementById('economyError').textContent, /economy\.manage/);
    assert.equal(doc.getElementById('economySwitch').disabled, false);
});

test('a file the server would refuse is shown as off, with the reason', async () => {
    const { doc, run } = setup(() => json({ enabled: false, problem: 'economy.json is not valid JSON, so the server treats the economy as off' }));
    await run('loadEconomy()');
    assert.equal(doc.getElementById('economyState').textContent, 'Off');
    assert.match(doc.getElementById('economyError').textContent, /not valid JSON/);
});
