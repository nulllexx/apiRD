'use strict';
/*
 * The Archives view -- End season and the archive records -- lifted out of
 * rdadmin.html and run against the DOM shim in ./dom.js.
 *
 * The server owns the record's shape and refuses anything else; these pin
 * the page to it: the form sends exactly the fields the server accepts,
 * links are built from the season number and never taken from a record,
 * nothing from a record becomes markup, and the progress view tracks the job.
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
const MARK_START = '/* --------------------------------------------------------- Season Archives */';
const MARK_END = '/* --------------------------------------------------------- Roles & Permissions */';

const html = fs.readFileSync(PAGE, 'utf8');
const start = html.indexOf(MARK_START);
const end = html.indexOf(MARK_END);
assert.ok(start >= 0 && end > start, `could not find the Season Archives block in ${PAGE}`);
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
    const table = el('table', 'archiveTable', el('div', 'archiveTableWrap'));
    el('tbody', null, table);
    el('p', 'archivesNote');
    el('button', 'seasonEndOpen', doc.body, { hidden: true });
    el('button', 'archiveNew', doc.body, { hidden: true });
    el('button', 'archivesRefresh');

    const editor = el('section', 'archiveEditor', doc.body, { hidden: true });
    el('h2', 'archiveEditorTitle', editor);
    el('p', 'archiveEditorMeta', editor);
    const form = el('form', 'archiveForm', editor);
    for (const id of ['archiveSeason', 'archiveTheme', 'archiveStarted', 'archiveEnded', 'archiveMinecraft', 'archiveHasWorld', 'archiveWorldUrl', 'archiveInfo']) {
        el('input', id, form);
    }
    el('p', 'archiveWorldInfo', form);
    const mods = el('table', 'archiveMods', form);
    el('tbody', null, mods);
    el('button', 'archiveAddMod', form);
    el('p', 'archiveError', form);
    el('button', 'archiveSave', form);
    el('button', 'archiveCancel', form);

    const job = el('section', 'seasonJob', doc.body, { hidden: true });
    for (const id of ['seasonJobTitle', 'seasonJobPercent', 'seasonJobDetail', 'seasonJobResult']) el('span', id, job);
    el('div', 'seasonJobFill', el('div', 'seasonJobBar', job));
    el('ol', 'seasonJobStages', job);
    el('ul', 'seasonJobNotes', job);

    const pending = el('section', 'seasonPending', doc.body, { hidden: true });
    for (const id of ['seasonPendingTitle', 'seasonPendingDetail', 'seasonPendingArchived', 'seasonPendingError']) el('p', id, pending);
    for (const id of ['seasonPendingArchive', 'seasonPendingRestart', 'seasonPendingCancel']) el('button', id, pending);
    el('span', 'seasonPendingArchiveLabel', doc.getElementById('seasonPendingArchive'));

    const overlay = el('div', 'seasonEndOverlay');
    for (const id of ['seasonEndTitle', 'seasonEndLoading', 'seasonEndError', 'seasonEndModsLabel']) el('p', id, overlay);
    const body = el('div', 'seasonEndBody', overlay, { hidden: true });
    el('dl', 'seasonEndSummary', body);
    el('ul', 'seasonEndMods', body);
    el('ul', 'seasonEndProblems', body);
    for (const id of ['seasonEndStarted', 'seasonEndEnded', 'seasonEndInfo', 'seasonEndAck',
                      'seasonEndNextSeason', 'seasonEndNextTheme', 'seasonEndSeed',
                      'seasonEndWhenRestart', 'seasonEndWhenNow']) el('input', id, body);
    for (const id of ['seasonEndSeedHint', 'seasonEndAckText', 'seasonEndWhenHint']) el('span', id, body);
    const staging = el('section', 'seasonModsSection', body, { hidden: true });
    for (const id of ['seasonModsIntro', 'seasonModsFrozen', 'seasonModsStatus', 'seasonModsError', 'seasonModsCurrentLabel']) el('p', id, staging);
    for (const id of ['seasonModsChanges', 'seasonModsNotes']) el('ul', id, staging);
    el('tbody', null, el('table', 'seasonModsTable', staging));
    const upload = el('div', 'seasonModsUpload', staging, { hidden: true });
    for (const id of ['seasonModsFileMods', 'seasonModsFilePlugins', 'seasonModsPassword']) el('input', id, upload);
    el('button', 'seasonModsUploadButton', upload);
    const clientBox = el('details', 'seasonClientModsBox', staging);
    for (const id of ['seasonClientModsLabel', 'seasonClientModsStatus']) el('p', id, clientBox);
    el('ul', 'seasonClientModsList', clientBox);
    const clientUpload = el('div', 'seasonClientModsUpload', clientBox, { hidden: true });
    for (const id of ['seasonClientModsFile', 'seasonClientModsPassword']) el('input', id, clientUpload);
    el('button', 'seasonClientModsUploadButton', clientUpload);
    // Applying mid-season: in the section, shown only in the Mods & plugins dialog.
    const apply = el('div', 'seasonModsApply', staging, { hidden: true });
    for (const id of ['seasonModsApplyIntro', 'seasonModsApplyBlocked', 'seasonModsApplyWhenHint', 'seasonModsApplyStatus']) el('p', id, apply);
    el('ul', 'seasonModsApplyWarnings', apply);
    const applyForm = el('div', 'seasonModsApplyForm', apply);
    for (const id of ['seasonModsApplyRestart', 'seasonModsApplyNow', 'seasonModsApplyAck', 'seasonModsApplyPassword']) el('input', id, applyForm);
    el('label', 'seasonModsApplyAckLabel', applyForm, { hidden: true });
    el('button', 'seasonModsApplyButton', applyForm);
    const undo = el('div', 'seasonModsUndo', staging, { hidden: true });
    el('p', 'seasonModsUndoDetail', undo);
    el('input', 'seasonModsUndoPassword', undo);
    el('button', 'seasonModsUndoButton', undo);
    el('p', 'seasonModsSnapshots', staging, { hidden: true });
    el('h4', 'seasonModsHeading', staging);
    // The End season dialog's place for the section, and the Mods & plugins dialog.
    const slot = el('div', 'seasonModsSlot', body);
    slot.appendChild(staging);
    el('button', 'seasonEndCancel', overlay);
    el('button', 'seasonEndConfirm', overlay);
    el('button', 'modsOpen', doc.body, { hidden: true });
    const modsOverlay = el('div', 'modsOverlay');
    el('div', 'modsDialogSlot', modsOverlay);
    el('button', 'modsClose', modsOverlay);

    // The cards in the view.
    const queued = el('section', 'modsQueued', doc.body, { hidden: true });
    for (const id of ['modsQueuedDetail', 'modsQueuedError']) el('p', id, queued);
    for (const id of ['modsQueuedOpen', 'modsQueuedCancel']) el('button', id, queued);
    const modsJob = el('section', 'modsJob', doc.body, { hidden: true });
    for (const id of ['modsJobTitle', 'modsJobPercent', 'modsJobDetail', 'modsJobResult']) el('span', id, modsJob);
    el('div', 'modsJobFill', el('div', 'modsJobBar', modsJob));
    el('ol', 'modsJobStages', modsJob);
    el('ul', 'modsJobNotes', modsJob);
    el('p', 'modsJobWarning', modsJob, { hidden: true });
    el('button', 'modsJobUndo', el('div', 'modsJobButtons', modsJob, { hidden: true }));
    return doc;
}

const json = (body, status = 200) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

function setup(fetchImpl = () => json({ archives: [] }), { permissions = null } = {}) {
    const doc = buildPage();
    const sent = [];
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        JSON, Array, Object, String, Number, Math, Promise, Error, Date, isNaN,
        setTimeout: () => 0, clearTimeout: () => {},
        canAccess: (p) => permissions === null || permissions.includes(p),
        formatBytes: (n) => `${n} B`,
        formatWhen: (iso) => `when(${iso})`,
        fetch: async (url, init = {}) => { sent.push({ url, init }); return fetchImpl(url, init); },
        asked: [],
        ask: async (opts) => { ctx.asked.push(opts); return ctx.answer !== false; },
        FormData: class { constructor() { this.entries = []; } append(...args) { this.entries.push(args); } },
        encodeURIComponent,
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    return { doc, ctx, sent, run: (code) => vm.runInContext(code, ctx) };
}

const record = (over = {}) => Object.assign({
    schema: 1, season: 9, theme: 'S8 reboot', started: '2026-08-01', ended: '2026-11-12',
    minecraft_version: '1.21.1',
    world: { file: 'Season_9.zip', url: 'javascript:alert(1)', size: 1234 },
    mods: [{ name: 'Mekanism', version: '10.7.7' }], additional_info: 'GG',
    created_at: '2026-11-12T20:00:00Z', created_by: 'bako', updated_at: '2026-11-12T20:00:00Z', updated_by: 'bako',
}, over);

test('records render as text, and links come from the season number', async () => {
    const hostile = record({ theme: '<img src=x onerror=alert(1)>' });
    const { doc, run } = setup(() => json({ archives: [
        { season: 9, file: 'Season_9.json', url: 'javascript:evil()', archive: hostile },
        { season: 2, file: 'Season_2.json', url: '/archives/Season_2.json', error: 'Not a valid archive record: <b>x</b>' },
    ] }));
    await run('loadArchives()');
    const body = doc.querySelector('#archiveTable tbody');
    assert.equal(body.querySelectorAll('img').length, 0);
    assert.equal(body.querySelectorAll('b').length, 0);
    const hrefs = body.querySelectorAll('a').map(a => a.href);
    assert.deepEqual(hrefs, ['/raindrippy/content/Season_9.zip', '/archives/Season_9.json', '/archives/Season_2.json']);
    const rows = body.querySelectorAll('tr');
    assert.match(rows[0].textContent, /<img src=x onerror=alert\(1\)>/);
    assert.match(rows[1].textContent, /Repair/);
});

test('without season.archives the records are not requested', async () => {
    const { doc, sent, run } = setup(undefined, { permissions: ['season.end'] });
    run('applyArchivesPermissions()');
    await run('loadArchives()');
    assert.equal(sent.length, 0);
    assert.equal(doc.getElementById('archiveNew').hidden, true);
    assert.equal(doc.getElementById('seasonEndOpen').hidden, false);
    assert.match(doc.getElementById('archivesNote').textContent, /season\.archives/);
});

test('the editor sends exactly the fields the server accepts, with the version', async () => {
    const { doc, sent, run } = setup((url, init) => {
        const own = record({ world: { file: 'Season_9.zip', url: '/raindrippy/content/Season_9.zip', size: 1234 } });
        if (init.method === 'PUT') return json({ archive: own, version: 'v2' });
        if (url.endsWith('/archives/9')) return json({ archive: own, version: 'v1' });
        return json({ archives: [] });
    });
    await run('openArchive(9)');
    assert.equal(doc.getElementById('archiveEditor').hidden, false);
    assert.equal(doc.getElementById('archiveSeason').readOnly, true, 'the season of an existing record is fixed');
    doc.getElementById('archiveTheme').value = '  S8 Reboot ';
    run(`addModRow('Create', '6.0.4')`);
    run(`addModRow('', '')`);
    await run('saveArchive()');

    const put = sent.find(s => s.init.method === 'PUT');
    assert.equal(put.url, '/api/admin/season/archives/9');
    assert.equal(put.init.headers['X-RD-Panel'], '1');
    const body = JSON.parse(put.init.body);
    assert.deepEqual(Object.keys(body), ['archive', 'version']);
    assert.equal(body.version, 'v1');
    assert.deepEqual(Object.keys(body.archive),
        ['season', 'theme', 'started', 'ended', 'minecraft_version', 'has_world', 'world_url', 'mods', 'additional_info']);
    assert.equal(body.archive.world_url, null, 'the default link is sent as none');
    assert.equal(body.archive.theme, 'S8 Reboot');
    assert.equal(body.archive.has_world, true);
    assert.deepEqual(body.archive.mods, [{ name: 'Mekanism', version: '10.7.7' }, { name: 'Create', version: '6.0.4' }]);
    assert.equal(doc.getElementById('archiveEditor').hidden, true, 'closed after saving');
});

test('a new record is created with create=true, and a bad season is caught first', async () => {
    const { doc, sent, run } = setup((url, init) => init.method === 'PUT' ? json({ archive: record({ season: 3 }) }) : json({ archives: [] }));
    run('newArchive()');
    assert.equal(doc.getElementById('archiveSeason').readOnly, false);
    await run('saveArchive()');
    assert.equal(sent.filter(s => s.init.method === 'PUT').length, 0);
    assert.match(doc.getElementById('archiveError').textContent, /whole number/);

    doc.getElementById('archiveSeason').value = '3';
    doc.getElementById('archiveHasWorld').checked = true;
    run('updateWorldInfo()');
    assert.equal(doc.getElementById('archiveWorldUrl').hidden, false, 'the link field shows with the checkbox');
    assert.equal(doc.getElementById('archiveWorldUrl').placeholder, '/raindrippy/content/Season_3.zip');
    doc.getElementById('archiveWorldUrl').value = ' https://cdn.example.com/s3.zip ';
    await run('saveArchive()');
    const put = sent.find(s => s.init.method === 'PUT');
    assert.equal(put.url, '/api/admin/season/archives/3?create=true');
    assert.equal(JSON.parse(put.init.body).archive.world_url, 'https://cdn.example.com/s3.zip');
});

test('a record with its own link opens with that link filled in', async () => {
    const { doc, run } = setup(() => json({
        archive: record({ world: { file: 'w.zip', url: 'https://cdn.example.com/w.zip', size: null } }), version: 'v1' }));
    await run('openArchive(9)');
    assert.equal(doc.getElementById('archiveWorldUrl').value, 'https://cdn.example.com/w.zip');
    assert.equal(doc.getElementById('archiveWorldUrl').hidden, false);
});

test('a refused save keeps the form open with the reason', async () => {
    const { doc, run } = setup((url, init) => init.method === 'PUT'
        ? json({ error: 'The record changed since you opened it.' }, 409)
        : json({ archive: record(), version: 'v1' }));
    await run('openArchive(9)');
    await run('saveArchive()');
    assert.equal(doc.getElementById('archiveEditor').hidden, false);
    assert.match(doc.getElementById('archiveError').textContent, /changed since.*still in the form/);
});

const plan = (over = {}) => Object.assign({
    season: 9, theme: 'S8 reboot', minecraft: '1.21.1', worlds: ['world', 'world_nether'],
    files: 1200, bytes: 500000, mods: [{ name: '<i>Mek</i>', version: '10.7.7', file: 'm.jar' }],
    zip_name: 'Season_9.zip', zip_url: '/raindrippy/content/Season_9.zip', record_url: '/archives/Season_9.json',
    zip_exists: false, record_exists: false, free_bytes: 9e9, enough_space: true,
    dimensions: ['world/DIM-1 (Nether)', 'world/DIM1 (The End)'],
    next_season: 10, current_seed: '-417', kept_worlds: ['eventhub', 'testing'], server_state: 'running',
}, over);

test('End season shows the plan, needs the acknowledgement, and sends the details', async () => {
    const { doc, sent, run } = setup((url, init) => {
        if (url.endsWith('/current')) return json(plan());
        if (init.method === 'POST') return json({ season: 9, state: 'running', stage_index: 0, stages: ['Check'], percent: 1 });
        return json({ job: null });
    });
    await run('openSeasonEnd()');
    assert.ok(doc.getElementById('seasonEndOverlay').classList.contains('open'));
    assert.equal(doc.getElementById('seasonEndTitle').textContent, 'End season 9?');
    assert.match(doc.getElementById('seasonEndSummary').textContent, /S8 reboot.*1\.21\.1.*world, world_nether.*Including.*world\/DIM-1 \(Nether\), world\/DIM1 \(The End\).*eventhub, testing.*stopped/s);
    assert.equal(doc.getElementById('seasonEndMods').querySelectorAll('i').length, 0, 'mod names are text');
    assert.equal(doc.getElementById('seasonEndNextSeason').value, '10');
    assert.match(doc.getElementById('seasonEndSeedHint').textContent, /-417/);
    assert.match(doc.getElementById('seasonEndAckText').textContent, /world, world_nether \(with the dimensions inside it\) are deleted.*eventhub, testing are kept/);
    const confirm = doc.getElementById('seasonEndConfirm');
    assert.equal(confirm.disabled, true, 'not until acknowledged');

    doc.getElementById('seasonEndAck').checked = true;
    run('updateSeasonConfirm()');
    assert.equal(confirm.disabled, true, 'not without a theme for the next season');
    doc.getElementById('seasonEndNextTheme').value = ' Glacier ';
    doc.getElementById('seasonEndNextSeason').value = '9';
    run('updateSeasonConfirm()');
    assert.equal(confirm.disabled, true, 'the next season must come after this one');
    doc.getElementById('seasonEndNextSeason').value = '10';
    run('updateSeasonConfirm()');
    assert.equal(confirm.disabled, false);
    doc.getElementById('seasonEndSeed').value = ' 42 ';
    doc.getElementById('seasonEndStarted').value = '2026-08-01';
    doc.getElementById('seasonEndInfo').value = 'GG';
    doc.getElementById('seasonEndWhenRestart').checked = false;
    doc.getElementById('seasonEndWhenNow').checked = true;
    run('updateSeasonWhen()');
    await run('confirmSeasonEnd()');

    const post = sent.find(s => s.init.method === 'POST');
    assert.equal(post.url, '/api/admin/season/end');
    assert.equal(post.init.headers['X-RD-Panel'], '1');
    const body = JSON.parse(post.init.body);
    assert.equal(body.season, 9, 'the season that was shown, so a change in between is caught');
    assert.equal(body.started, '2026-08-01');
    assert.equal(body.additional_info, 'GG');
    assert.match(body.ended, /^\d{4}-\d{2}-\d{2}$/, 'defaults to today');
    assert.deepEqual([body.next_season, body.next_theme, body.seed], [10, 'Glacier', '42']);
    assert.equal(doc.getElementById('seasonEndOverlay').classList.contains('open'), false);
    assert.equal(doc.getElementById('seasonJob').hidden, false, 'progress shows straight away');
});

test('End season cannot be confirmed when the season already looks ended', async () => {
    const { doc, run } = setup(() => json(plan({ zip_exists: true, enough_space: false, server_state: 'unknown' })));
    await run('openSeasonEnd()');
    doc.getElementById('seasonEndAck').checked = true;
    run('updateSeasonConfirm()');
    assert.equal(doc.getElementById('seasonEndConfirm').disabled, true);
    const problems = doc.getElementById('seasonEndProblems').querySelectorAll('li').map(li => li.textContent);
    assert.equal(problems.length, 3);
    assert.match(problems[0], /Season_9\.zip already exists/);
    assert.match(problems[2], /can't be stopped and restarted safely/);
});

test('progress shows the stage, bytes and stages, then the results', () => {
    const { doc, run, ctx } = setup();
    ctx.running = {
        season: 9, state: 'running', stage: 'zip', stage_label: 'Zipping the world and mods', stage_index: 2,
        stages: ['Check', 'Pause', 'Zip', 'Resume', 'Publish', 'Record'], percent: 47.6,
        bytes_done: 100, bytes_total: 200, files_done: 3, files_total: 9,
        current_file: 'Season_9/world/<b>r.0.0.mca</b>', notes: [], started_by: 'bako', started_at: 'x',
    };
    run('renderSeasonJob(running)');
    assert.match(doc.getElementById('seasonJobTitle').textContent, /Zipping the world and mods/);
    assert.equal(doc.getElementById('seasonJobPercent').textContent, '48%');
    assert.equal(doc.getElementById('seasonJobFill').style.width, '48%');
    assert.match(doc.getElementById('seasonJobDetail').textContent, /100 B of 200 B · 3 of 9 files · Season_9\/world\/<b>r\.0\.0\.mca<\/b>/);
    const states = doc.getElementById('seasonJobStages').querySelectorAll('li').map(li => li.className);
    assert.deepEqual(states, ['done', 'done', 'current', 'pending', 'pending', 'pending']);

    ctx.finished = Object.assign({}, ctx.running, { state: 'done', percent: 100, zip_url: 'javascript:x', record_url: 'javascript:y',
                                                    notes: ['The server is stopped, so there was nothing to pause'] });
    run('renderSeasonJob(finished)');
    assert.ok(doc.getElementById('seasonJob').classList.contains('done'));
    assert.deepEqual(doc.getElementById('seasonJobResult').querySelectorAll('a').map(a => a.href),
        ['/raindrippy/content/Season_9.zip', '/archives/Season_9.json']);
    assert.match(doc.getElementById('seasonJobNotes').textContent, /stopped/);

    ctx.failed = Object.assign({}, ctx.running, { state: 'failed', stage_index: 1, error: 'World saving couldn\'t be paused' });
    run('renderSeasonJob(failed)');
    assert.deepEqual(doc.getElementById('seasonJobStages').querySelectorAll('li').map(li => li.className),
        ['done', 'failed', 'pending', 'pending', 'pending', 'pending']);
    assert.match(doc.getElementById('seasonJobResult').textContent, /couldn't be paused/);
});

test('End season defaults to the next restart, and says when that is', async () => {
    const { doc, sent, run } = setup((url, init) => {
        if (url.endsWith('/current')) return json(plan());
        if (url.endsWith('/end/status')) return json({ job: null, pending: null, next_restart: '2026-12-03T02:00:00Z' });
        if (init.method === 'POST') return json({ pending: { request: JSON.parse(init.body), queued_by: 'bako', queued_at: '2026-12-02T15:00:00Z' } });
        return json({ archives: [] });
    });
    await run('refreshSeasonJob()');
    await run('openSeasonEnd()');
    assert.equal(doc.getElementById('seasonEndWhenRestart').checked, true, 'the next restart is the default');
    assert.match(doc.getElementById('seasonEndWhenHint').textContent, /archived now, without a restart.*when\(2026-12-03T02:00:00Z\)/);
    assert.match(doc.getElementById('seasonEndAckText').textContent, /published straight away.*At that restart.*world, world_nether.*deleted.*A Stop does the same/);
    assert.equal(doc.getElementById('seasonEndConfirm').textContent, 'End season at the next restart');
    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    await run('confirmSeasonEnd()');

    const body = JSON.parse(sent.find(s => s.init.method === 'POST').init.body);
    assert.equal(body.at_next_restart, true);
    assert.equal(doc.getElementById('seasonEndOverlay').classList.contains('open'), false);
    assert.equal(doc.getElementById('seasonJob').hidden, true, 'no job runs');
    assert.equal(doc.getElementById('seasonPending').hidden, false, 'the queued end shows instead');
    assert.equal(doc.getElementById('seasonPendingTitle').textContent, 'Season 9 ends at the next restart');
});

test('queueing the end archives the world straight away when the server allows it', async () => {
    const archiving = { kind: 'archive', season: 9, state: 'running', stage_label: 'Zipping the world and mods', stages: ['Check', 'Save', 'Zip'], stage_index: 2, percent: 40 };
    const { doc, run } = setup((url, init) => {
        if (url.endsWith('/current')) return json(plan());
        if (init.method === 'POST') return json({ pending: { request: JSON.parse(init.body), queued_by: 'bako', queued_at: '2026-12-02T15:00:00Z' }, job: archiving, archive_skipped: null });
        return json({ job: archiving, pending: null });
    });
    await run('openSeasonEnd()');
    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    await run('confirmSeasonEnd()');
    assert.equal(doc.getElementById('seasonPending').hidden, false);
    assert.equal(doc.getElementById('seasonJob').hidden, false, 'the archive runs');
    assert.equal(doc.getElementById('seasonJobTitle').textContent, 'Archiving season 9: Zipping the world and mods…');
    run(`renderSeasonJob(${JSON.stringify(Object.assign({}, archiving, { state: 'done' }))})`);
    assert.equal(doc.getElementById('seasonJobTitle').textContent, 'Season 9 is archived');
});

test('when the world can\'t be archived yet, queueing says why', async () => {
    const { doc, run } = setup((url, init) => {
        if (url.endsWith('/current')) return json(plan());
        if (init.method === 'POST') return json({ pending: { request: JSON.parse(init.body), queued_by: 'bako', queued_at: '2026-12-02T15:00:00Z' }, job: null, archive_skipped: 'RCON isn\'t configured' });
        return json({ job: null, pending: null });
    });
    await run('openSeasonEnd()');
    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    await run('confirmSeasonEnd()');
    assert.equal(doc.getElementById('seasonJob').hidden, true);
    assert.equal(doc.getElementById('seasonPendingError').textContent, 'RCON isn\'t configured');
    assert.equal(doc.getElementById('seasonPendingArchived').textContent, 'The world isn\'t archived yet.');
    assert.equal(doc.getElementById('seasonPendingArchiveLabel').textContent, 'Archive now');
});

test('ending now stops the server straight away', async () => {
    const { doc, sent, run } = setup((url, init) => url.endsWith('/current') ? json(plan())
        : init.method === 'POST' ? json({ season: 9, state: 'running', stages: ['Check'], stage_index: 0 })
        : json({ job: null }));
    await run('openSeasonEnd()');
    assert.match(doc.getElementById('seasonEndWhenHint').textContent, /No restart is scheduled/);
    doc.getElementById('seasonEndWhenRestart').checked = false;
    doc.getElementById('seasonEndWhenNow').checked = true;
    run('updateSeasonWhen()');
    assert.equal(doc.getElementById('seasonEndWhenHint').textContent, '');
    assert.match(doc.getElementById('seasonEndAckText').textContent, /stopped now/);
    assert.equal(doc.getElementById('seasonEndConfirm').textContent, 'End season and reset world now');
    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    await run('confirmSeasonEnd()');
    assert.equal(JSON.parse(sent.find(s => s.init.method === 'POST').init.body).at_next_restart, false);
    assert.equal(doc.getElementById('seasonJob').hidden, false);
});

test('a season end already queued blocks queueing another', async () => {
    const { doc, run } = setup(() => json(plan({ queued: true })));
    await run('openSeasonEnd()');
    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    assert.equal(doc.getElementById('seasonEndConfirm').disabled, true);
    assert.match(doc.getElementById('seasonEndProblems').textContent, /already queued for the next restart/);
});

const queued = (over = {}) => Object.assign({
    request: { season: 9, next_season: 10, next_theme: '<b>Glacier</b>', seed: '42' },
    queued_by: 'bako', queued_at: '2026-12-02T15:00:00Z',
}, over);

test('a queued end shows what happens and when, and can be run now or removed', async () => {
    let status = { job: null, pending: queued(), next_restart: '2026-12-03T02:00:00Z' };
    const { doc, sent, run, ctx } = setup((url, init) => {
        if (url.endsWith('/end/status')) return json(status);
        if (init.method === 'POST') { status = { job: { season: 9, state: 'running', stages: ['Check'], stage_index: 0, percent: 1 }, pending: null }; return json({ job: 'j' }, 202); }
        if (init.method === 'DELETE') return json({ pending: null });
        return json({ archives: [] });
    });
    await run('refreshSeasonJob()');
    const box = doc.getElementById('seasonPending');
    assert.equal(box.hidden, false);
    assert.equal(doc.getElementById('seasonPendingTitle').textContent, 'Season 9 ends at the next restart');
    assert.match(doc.getElementById('seasonPendingDetail').textContent,
        /season 10 \(<b>Glacier<\/b>\) starts on a new world with seed 42\. The next scheduled restart is when\(2026-12-03T02:00:00Z\)\. Queued by bako/);
    assert.equal(box.querySelectorAll('b').length, 0, 'the theme is text');

    ctx.answer = false;
    await run('restartPendingSeason()');
    assert.equal(sent.filter(s => s.init.method === 'POST').length, 0, 'not without confirming');
    ctx.answer = true;
    await run('restartPendingSeason()');
    assert.match(ctx.asked[1].title, /Restart now and end season 9/);
    const post = sent.find(s => s.init.method === 'POST');
    assert.equal(post.url, '/api/admin/season/pending/restart');
    assert.equal(post.init.headers['X-RD-Panel'], '1');
    assert.equal(box.hidden, true);
    assert.equal(doc.getElementById('seasonJob').hidden, false, 'the restart is the job');
});

test('a queued end can be archived now, and says when it was', async () => {
    let status = { job: null, pending: queued(), next_restart: null };
    const { doc, sent, run } = setup((url, init) => {
        if (init.method === 'POST') return json({ kind: 'archive', season: 9, state: 'running', stage_label: 'Checking', stages: ['Check'], stage_index: 0, percent: 1 }, 202);
        return json(status);
    });
    await run('refreshSeasonJob()');
    assert.equal(doc.getElementById('seasonPendingArchived').textContent, 'The world isn\'t archived yet.');
    await run('archivePendingSeason()');
    const post = sent.find(s => s.init.method === 'POST');
    assert.equal(post.url, '/api/admin/season/pending/archive');
    assert.equal(post.init.headers['X-RD-Panel'], '1');
    assert.equal(doc.getElementById('seasonJobTitle').textContent, 'Archiving season 9: Checking…');

    status = { job: null, pending: queued({ archived: { at: '2026-12-03T18:25:00Z', by: 'bako', size: 1234 } }), next_restart: null };
    await run('refreshSeasonJob()');
    assert.match(doc.getElementById('seasonPendingArchived').textContent,
        /archived when\(2026-12-03T18:25:00Z\) by bako \(1234 B\).*replaces it with the final world/);
    assert.equal(doc.getElementById('seasonPendingArchiveLabel').textContent, 'Archive again');
});

test('removing a queued end that was archived early says the archive goes too', async () => {
    const { run, ctx } = setup((url, init) => init.method === 'DELETE' ? json({ pending: null })
        : json({ job: null, pending: queued({ archived: { at: '2026-12-03T18:25:00Z', by: 'bako', size: 1 } }), next_restart: null }));
    await run('refreshSeasonJob()');
    await run('cancelPendingSeason()');
    assert.match(ctx.asked[0].body, /early archive's download and record/);
});

test('a queued end can be removed', async () => {
    const { doc, sent, run } = setup((url, init) => init.method === 'DELETE' ? json({ pending: null })
        : json({ job: null, pending: queued(), next_restart: null }));
    await run('refreshSeasonJob()');
    assert.match(doc.getElementById('seasonPendingDetail').textContent, /No restart is scheduled/);
    await run('cancelPendingSeason()');
    assert.equal(sent.find(s => s.init.method === 'DELETE').url, '/api/admin/season/pending');
    assert.equal(doc.getElementById('seasonPending').hidden, true);
});

test('an unreadable queued end can only be removed', async () => {
    const { doc, run } = setup(() => json({ job: null, pending: null, pending_error: 'the queued season end can\'t be read (EOF)' }));
    await run('refreshSeasonJob()');
    assert.equal(doc.getElementById('seasonPending').hidden, false);
    assert.match(doc.getElementById('seasonPendingDetail').textContent, /can't be read.*Restarts go ahead without ending the season/);
    assert.equal(doc.getElementById('seasonPendingRestart').hidden, true);
});

/* --- The next season's mods and plugins */

const tick = () => new Promise(resolve => setTimeout(resolve, 0));

const modsOverview = (over = {}) => Object.assign({
    current: [
        { kind: 'mods', file: 'create-6.0.6.jar', name: '<b>Create</b>', version: '6.0.6', size: 10, removed: false, replaced_by: 'create-6.0.7.jar' },
        { kind: 'mods', file: 'pricecore-1.0.0.jar', name: 'PriceCore', version: '1.0.0', size: 10, removed: false, replaced_by: null },
        { kind: 'plugins', file: 'EssentialsX-2.21.jar', name: 'Essentials', version: '2.21', size: 10, removed: true, replaced_by: null },
    ],
    sides: [
        { key: 'create', file: 'create-6.0.6.jar', detected: 'required', side: 'required', overridden: false, reason: 'Players need it to join' },
        { key: 'pricecore', file: 'pricecore-1.0.0.jar', detected: 'server', side: 'required', overridden: true, reason: 'Set by staff' },
    ],
    staged: {
        version: 'v2', empty: false, leaving: 2, notes: ['plugins/Gone.jar was marked for removal but is no longer on the server'],
        uploads: [{ kind: 'mods', file: 'create-6.0.7.jar', name: '<img src=x onerror=alert(1)>', version: '6.0.7', size: 2048,
                    sha256: 'a'.repeat(56) + 'deadbeef', uploaded_by: 'bako', replaces: ['create-6.0.6.jar'] }],
        removals: [{ kind: 'plugins', file: 'EssentialsX-2.21.jar', by: 'bako', at: 'x' }],
    },
    client_only: [{ name: '<b>Siege</b> Client', version: '1.33', file: '[1.21.1-neoforge]-Siege-Client-1.33.jar', size: 2048, ids: ['siegeclient'] }],
    sides_error: null, frozen: null, can_change: true, limits: { max_jar_bytes: 1000, max_staged: 300, max_client_only: 200 },
}, over);

function modsSetup(over = {}, options = {}) {
    return setup((url, init) => {
        if (url.endsWith('/season/current')) return json(plan({ next_mods: { version: 'v1', empty: true, uploads: [], removals: [], notes: [], leaving: 0 } }));
        if (url === '/api/admin/mods') return json(modsOverview(over));
        if (url === '/api/admin/season/end') return json({ season: 9, state: 'running', stage_index: 0, stages: ['Check'], percent: 1 });
        if (options.respond) return options.respond(url, init);
        return json({ job: null });
    }, options);
}

test('the mods section shows what is staged as text, and End season sends the version it showed', async () => {
    const { doc, sent, run } = modsSetup();
    await run('openSeasonEnd()');
    await tick();
    assert.equal(doc.getElementById('seasonModsSection').hidden, false);
    const changes = doc.getElementById('seasonModsChanges');
    assert.equal(changes.querySelectorAll('img').length, 0, 'jar names are text');
    assert.match(changes.textContent, /Add mod <img src=x onerror=alert\(1\)> 6\.0\.7.*replaces create-6\.0\.6\.jar.*uploaded by bako.*aaaaaaaa…deadbeef/s);
    assert.match(changes.textContent, /Remove plugin EssentialsX-2\.21\.jar/);
    assert.match(doc.getElementById('seasonModsNotes').textContent, /no longer on the server/);
    assert.match(doc.getElementById('seasonModsCurrentLabel').textContent, /2 mods, 1 plugin \(2 leaving next season\)/);

    const rows = doc.getElementById('seasonModsTable').querySelectorAll('tbody tr');
    assert.equal(rows.length, 3);
    assert.equal(rows[0].querySelectorAll('b').length, 0);
    assert.match(rows[0].textContent, /Replaced by create-6\.0\.7\.jar/);
    const selects = doc.getElementById('seasonModsTable').querySelectorAll('select');
    assert.equal(selects.length, 2, 'plugins have no player choice');
    assert.equal(selects[0].value, 'auto');
    assert.equal(selects[1].value, 'required', 'a staff choice shows as itself');
    assert.match(rows[2].textContent, /Server only/);
    assert.equal(doc.getElementById('seasonModsUpload').hidden, false);

    doc.getElementById('seasonEndAck').checked = true;
    doc.getElementById('seasonEndNextTheme').value = 'Glacier';
    run('updateSeasonConfirm()');
    await run('confirmSeasonEnd()');
    const post = sent.find(s => s.url === '/api/admin/season/end');
    assert.equal(JSON.parse(post.init.body).mods_version, 'v2', 'the staged version on screen, not the plan\'s older one');
});

test('uploads send the password and one jar each, with the panel header, and stop at a wrong password', async () => {
    let posts = 0;
    const { doc, sent, run } = modsSetup({}, {
        respond: (url, init) => {
            if (init.method === 'POST' && url.startsWith('/api/admin/mods/staged/')) {
                posts++;
                return posts === 1
                    ? json({ uploaded: {}, overview: modsOverview() })
                    : json({ error: 'That password is not right.' }, 401);
            }
            return json({ job: null });
        },
    });
    await run('openSeasonEnd()');
    await tick();
    doc.getElementById('seasonModsFileMods').files = [
        { name: 'spark.jar', size: 10 }, { name: 'jei.jar', size: 10 }, { name: 'notes.txt', size: 1 }, { name: 'huge.jar', size: 5000 },
    ];
    doc.getElementById('seasonModsFilePlugins').files = [{ name: 'Vault.jar', size: 10 }];
    doc.getElementById('seasonModsPassword').value = 'correct horse';
    await run('uploadSeasonMods()');

    const uploads = sent.filter(s => s.init.method === 'POST' && s.url.startsWith('/api/admin/mods/staged/'));
    assert.deepEqual(uploads.map(u => u.url), ['/api/admin/mods/staged/mods', '/api/admin/mods/staged/mods'],
        'the wrong password stops the rest; the plugin is never sent');
    assert.equal(uploads[0].init.headers['X-RD-Panel'], '1');
    assert.deepEqual(uploads[0].init.body.entries.map(e => e[0]), ['password', 'file'], 'the password goes first');
    assert.equal(uploads[0].init.body.entries[0][1], 'correct horse');
    assert.equal(uploads[0].init.body.entries[1][2], 'spark.jar');
    const error = doc.getElementById('seasonModsError').textContent;
    assert.match(error, /notes\.txt: not a \.jar file/);
    assert.match(error, /huge\.jar: larger than/);
    assert.match(error, /jei\.jar: That password is not right\./);
    assert.match(error, /Vault\.jar: not sent/);
    assert.match(doc.getElementById('seasonModsStatus').textContent, /Staged 1 jar/);
    assert.equal(doc.getElementById('seasonModsPassword').value, '', 'the password is not kept in the form');
});

test('a choice of who needs a mod, a removal, and taking an upload back each send one request', async () => {
    const { doc, sent, run } = modsSetup({}, { respond: () => json(modsOverview()) });
    await run('openSeasonEnd()');
    await tick();
    const select = doc.getElementById('seasonModsTable').querySelectorAll('select')[1];
    select.value = 'auto';
    select.dispatch('change');
    await tick();
    const side = sent.find(s => s.url === '/api/admin/mods/sides');
    assert.deepEqual(JSON.parse(side.init.body), { key: 'pricecore', side: null }, 'auto clears the choice');
    assert.equal(side.init.headers['X-RD-Panel'], '1');

    const box = doc.getElementById('seasonModsTable').querySelectorAll('input')[0];
    box.checked = true;
    box.dispatch('change');
    await tick();
    const removal = sent.find(s => s.url === '/api/admin/mods/removals');
    assert.deepEqual(JSON.parse(removal.init.body), { kind: 'mods', file: 'pricecore-1.0.0.jar', remove: true });

    doc.getElementById('seasonModsChanges').querySelectorAll('button')[0].dispatch('click');
    await tick();
    const unstage = sent.find(s => s.init.method === 'DELETE');
    assert.equal(unstage.url, '/api/admin/mods/staged/mods/create-6.0.7.jar');
});

test('client-only mods are listed as text, and can be added and removed even while a season end is queued', async () => {
    const { doc, sent, run, ctx } = modsSetup({ frozen: 'A season end is queued for the next restart.' }, {
        respond: (url, init) => (init.method === 'POST' || init.method === 'DELETE')
            ? json(init.method === 'POST' ? { uploaded: {}, overview: modsOverview() } : modsOverview())
            : json({ job: null }),
    });
    await run('openSeasonEnd()');
    await tick();
    assert.equal(doc.getElementById('seasonModsUpload').hidden, true, 'next season\'s uploads are frozen');
    assert.equal(doc.getElementById('seasonClientModsUpload').hidden, false, 'client-only uploads are not');
    assert.equal(doc.getElementById('seasonClientModsLabel').textContent, 'Client-only mods for players: 1');
    const list = doc.getElementById('seasonClientModsList');
    assert.equal(list.querySelectorAll('b').length, 0, 'names are text');
    assert.match(list.textContent, /<b>Siege<\/b> Client 1\.33 \(\[1\.21\.1-neoforge\]-Siege-Client-1\.33\.jar, 2048 B\)/);

    doc.getElementById('seasonClientModsFile').files = [{ name: 'minimap.jar', size: 10 }];
    doc.getElementById('seasonClientModsPassword').value = 'correct horse';
    await run('uploadClientOnlyMods()');
    const post = sent.find(s => s.init.method === 'POST');
    assert.equal(post.url, '/api/admin/mods/staged/client');
    assert.equal(post.init.headers['X-RD-Panel'], '1');
    assert.deepEqual(post.init.body.entries.map(e => e[0]), ['password', 'file']);
    assert.match(doc.getElementById('seasonClientModsStatus').textContent, /Added 1 client-only jar for players/);
    assert.equal(doc.getElementById('seasonClientModsPassword').value, '', 'the password is not kept');

    ctx.answer = false;
    doc.getElementById('seasonClientModsList').querySelectorAll('button')[0].dispatch('click');
    await tick();
    assert.equal(sent.filter(s => s.init.method === 'DELETE').length, 0, 'not without confirming');
    ctx.answer = true;
    doc.getElementById('seasonClientModsList').querySelectorAll('button')[0].dispatch('click');
    await tick();
    await tick();
    const del = sent.find(s => s.init.method === 'DELETE');
    assert.equal(del.url, '/api/admin/mods/client/%5B1.21.1-neoforge%5D-Siege-Client-1.33.jar');
});

test('without mods.upload, client-only mods are only listed', async () => {
    const { doc, run } = modsSetup({ can_change: false });
    await run('openSeasonEnd()');
    await tick();
    assert.equal(doc.getElementById('seasonClientModsUpload').hidden, true);
    assert.equal(doc.getElementById('seasonClientModsList').querySelectorAll('button').length, 0);
});

test('without mods.upload, or while a season end is queued, the staged mods can only be looked at', async () => {
    for (const [over, permissions, why] of [
        [{ can_change: false }, ['season.end'], /needs the mods\.upload permission/],
        [{ frozen: 'A season end is queued for the next restart' }, null, null],
    ]) {
        const { doc, run } = modsSetup(over, { permissions });
        await run('openSeasonEnd()');
        await tick();
        assert.equal(doc.getElementById('seasonModsUpload').hidden, true);
        assert.equal(doc.getElementById('seasonModsChanges').querySelectorAll('button').length, 0);
        assert.equal(doc.getElementById('seasonModsTable').querySelectorAll('input').length, 0);
        if (why) {
            assert.match(doc.getElementById('seasonModsIntro').textContent, why);
            assert.equal(doc.getElementById('seasonModsTable').querySelectorAll('select').length, 0);
        } else {
            assert.equal(doc.getElementById('seasonModsFrozen').hidden, false);
            assert.match(doc.getElementById('seasonModsFrozen').textContent, /queued/);
        }
    }
});

/* --- Applying the staged mods and plugins mid-season */

const applyPart = (over = {}) => Object.assign({
    warnings: ['<b>Mekanism</b> is removed: its blocks, items and creatures disappear'],
    blocked: null, pending: null, pending_error: null, job: null, last: null, last_error: null,
    snapshots: [], snapshot_dir: '/data/world-snapshots', keep_snapshots: 3, next_restart: null, server_state: 'running',
}, over);

const modsJob = (over = {}) => Object.assign({
    kind: 'mods', season: 9, state: 'running', stage: 'zip', stage_label: 'Taking a snapshot of the world', stage_index: 2,
    stages: ['Check', 'Stop', 'Snapshot', 'Install', 'Start', 'Wait'], percent: 40, bytes_done: 4, bytes_total: 10,
    notes: ['<i>note</i>'], warning: null, error: null, started_by: 'bako', started_at: 'x',
}, over);

test('the Mods & plugins dialog borrows the staged mods section, and End season gets it back without Apply', async () => {
    const { doc, run } = modsSetup({ apply: applyPart() });
    run('archivesInit()');
    assert.equal(doc.getElementById('modsOpen').hidden, false);
    await run('openModsDialog()');
    const section = doc.getElementById('seasonModsSection');
    assert.equal(section.parentNode.id, 'modsDialogSlot');
    assert.equal(doc.getElementById('modsOverlay').classList.contains('open'), true);
    assert.equal(doc.getElementById('seasonModsApply').hidden, false);
    assert.equal(doc.getElementById('seasonModsHeading').textContent, 'Staged mods & plugins');
    assert.match(doc.getElementById('seasonModsIntro').textContent, /or when you apply them below/);
    const warnings = doc.getElementById('seasonModsApplyWarnings');
    assert.equal(warnings.querySelectorAll('b').length, 0, 'warnings are text');
    assert.match(warnings.textContent, /<b>Mekanism<\/b> is removed/);

    run('closeModsDialog()');
    assert.equal(section.parentNode.id, 'seasonModsSlot');
    await run('openSeasonEnd()');
    await tick();
    assert.equal(section.parentNode.id, 'seasonModsSlot');
    assert.equal(doc.getElementById('seasonModsApply').hidden, true, 'ending the season installs them anyway');
    assert.equal(doc.getElementById('seasonModsUndo').hidden, true);
});

test('applying needs the password, and the acknowledgement when something is removed, and sends the version shown', async () => {
    const { doc, sent, run } = modsSetup({ apply: applyPart() }, {
        respond: (url, init) => url === '/api/admin/mods/apply' && init.method === 'POST'
            ? json(modsOverview({ frozen: 'Queued', apply: applyPart({ pending: { version: 'v2', queued_by: 'bako', queued_at: 't' } }) }))
            : json({ job: null }),
    });
    await run('openModsDialog()');
    const button = doc.getElementById('seasonModsApplyButton');
    assert.equal(button.textContent, 'Apply at the next restart');
    assert.equal(doc.getElementById('seasonModsApplyAckLabel').hidden, false);
    assert.equal(button.disabled, true, 'no password yet');
    doc.getElementById('seasonModsApplyPassword').value = 'correct horse';
    run('updateModsApplyButton()');
    assert.equal(button.disabled, true, 'not acknowledged');
    doc.getElementById('seasonModsApplyAck').checked = true;
    run('updateModsApplyButton()');
    assert.equal(button.disabled, false);

    await run('applyStagedMods()');
    const post = sent.find(s => s.url === '/api/admin/mods/apply' && s.init.method === 'POST');
    assert.deepEqual(JSON.parse(post.init.body), { when: 'restart', version: 'v2', password: 'correct horse' });
    assert.equal(post.init.headers['X-RD-Panel'], '1');
    assert.equal(doc.getElementById('seasonModsApplyPassword').value, '', 'the password is not kept');
    assert.equal(doc.getElementById('modsQueued').hidden, false, 'the queued card shows');
    assert.match(doc.getElementById('modsQueuedDetail').textContent, /Queued by bako/);
    assert.equal(doc.getElementById('seasonModsApplyRestart').disabled, true, 'only "now" is left once queued');
    assert.equal(doc.getElementById('seasonModsApplyNow').checked, true);
});

test('applying now closes the dialog and follows the job in the view', async () => {
    const { doc, sent, run } = modsSetup({ apply: applyPart({ warnings: [], server_state: 'running' }) }, {
        respond: (url, init) => url === '/api/admin/mods/apply' && init.method === 'POST'
            ? json({ job: modsJob() }, 202)
            : json({ job: null }),
    });
    await run('openModsDialog()');
    doc.getElementById('seasonModsApplyNow').checked = true;
    doc.getElementById('seasonModsApplyRestart').checked = false;
    run('renderModsApply(seasonModsState, true)');
    assert.equal(doc.getElementById('seasonModsApplyButton').textContent, 'Apply and restart now');
    assert.equal(doc.getElementById('seasonModsApplyAckLabel').hidden, true, 'nothing to acknowledge');
    doc.getElementById('seasonModsApplyPassword').value = 'pw';
    await run('applyStagedMods()');
    assert.equal(JSON.parse(sent.find(s => s.init.method === 'POST').init.body).when, 'now');
    assert.equal(doc.getElementById('modsOverlay').classList.contains('open'), false);
    assert.equal(doc.getElementById('seasonModsSection').parentNode.id, 'seasonModsSlot');
    assert.equal(doc.getElementById('modsJob').hidden, false);
    assert.match(doc.getElementById('modsJobTitle').textContent, /Applying the staged mods and plugins: Taking a snapshot/);
    assert.equal(doc.getElementById('modsJobNotes').querySelectorAll('i').length, 0, 'notes are text');
});

test('a blocked apply says why and offers no form', async () => {
    const { doc, run } = modsSetup({ apply: applyPart({ blocked: 'A season end is queued for the next restart' }) });
    await run('openModsDialog()');
    assert.equal(doc.getElementById('seasonModsApplyBlocked').hidden, false);
    assert.match(doc.getElementById('seasonModsApplyBlocked').textContent, /season end is queued/);
    assert.equal(doc.getElementById('seasonModsApplyForm').hidden, true);
});

test('without mods.upload the dialog shows the staged changes but not Apply or Undo', async () => {
    const last = { by: 'bako', at: 't', installed: [{ name: 'Create', version: '6.0.7', file: 'c.jar' }], moved: [] };
    const { doc, run } = modsSetup({ can_change: false, apply: applyPart({ last }) }, { permissions: ['season.end'] });
    run('archivesInit()');
    assert.equal(doc.getElementById('modsOpen').hidden, false, 'season.end can look');
    await run('openModsDialog()');
    assert.equal(doc.getElementById('seasonModsApply').hidden, true);
    assert.equal(doc.getElementById('seasonModsUndo').hidden, true);
});

test('the last apply can be undone with the password, after a confirmation', async () => {
    const last = { by: 'bako', at: 't', installed: [{ name: '<b>Create</b>', version: '6.0.7', file: 'c.jar' }],
                   moved: [{ name: 'Create', version: '6.0.6', file: 'c6.jar' }] };
    const { doc, sent, run, ctx } = modsSetup({ staged: { version: 'v3', empty: true, uploads: [], removals: [], notes: [] }, apply: applyPart({ last, warnings: [] }) }, {
        respond: (url) => url === '/api/admin/mods/apply/undo'
            ? json({ job: modsJob({ kind: 'mods-undo', stage_label: 'Putting the previous mods and plugins back' }) }, 202)
            : json({ job: null }),
    });
    await run('openModsDialog()');
    assert.equal(doc.getElementById('seasonModsApply').hidden, true, 'nothing staged to apply');
    assert.equal(doc.getElementById('seasonModsUndo').hidden, false);
    assert.match(doc.getElementById('seasonModsUndoDetail').textContent, /put in <b>Create<\/b> 6\.0\.7\. It took out Create 6\.0\.6\./);

    ctx.answer = false;
    await run('undoModsApply()');
    assert.equal(sent.filter(s => s.url === '/api/admin/mods/apply/undo').length, 0, 'not without the confirmation');
    ctx.answer = true;
    doc.getElementById('seasonModsUndoPassword').value = 'correct horse';
    await run('undoModsApply()');
    const post = sent.find(s => s.url === '/api/admin/mods/apply/undo');
    assert.deepEqual(JSON.parse(post.init.body), { password: 'correct horse' });
    assert.equal(doc.getElementById('seasonModsUndoPassword').value, '');
    assert.match(doc.getElementById('modsJobTitle').textContent, /Undoing the last mod apply/);
});

test('an apply the server never answered after offers the undo; a queued one can be called off', async () => {
    const last = { by: 'bako', at: 't', installed: [], moved: [] };
    const { doc, sent, run } = modsSetup({}, {
        respond: (url, init) => {
            if (url === '/api/admin/mods/apply' && !init.method) {
                return json(applyPart({
                    last, pending: { version: 'v2', queued_by: 'bako', queued_at: 't' },
                    job: modsJob({ state: 'done', percent: 100, warning: 'The server was started, but it hasn\'t answered in 15 minutes.' }),
                }));
            }
            if (url === '/api/admin/mods/apply/pending') return json(modsOverview({ apply: applyPart() }));
            return json({ job: null });
        },
    });
    run('archivesInit()');
    await tick();
    assert.equal(doc.getElementById('modsJob').hidden, false);
    assert.equal(doc.getElementById('modsJobTitle').textContent, 'The staged mods and plugins were applied');
    assert.equal(doc.getElementById('modsJobWarning').hidden, false);
    assert.match(doc.getElementById('modsJobWarning').textContent, /hasn't answered/);
    assert.equal(doc.getElementById('modsJobButtons').hidden, false, 'Undo is offered');
    assert.equal(doc.getElementById('modsQueued').hidden, false);

    await run('cancelModsApply()');
    const del = sent.find(s => s.url === '/api/admin/mods/apply/pending');
    assert.equal(del.init.method, 'DELETE');
    assert.equal(del.init.headers['X-RD-Panel'], '1');
    assert.equal(doc.getElementById('modsQueued').hidden, true);
});
