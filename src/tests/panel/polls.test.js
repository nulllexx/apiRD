'use strict';
/*
 * The Polls tab's real JavaScript, lifted straight out of rdadmin.html and run
 * against the DOM shim in ./dom.js.
 *
 * The point is to execute the branches rather than read them: which bar is
 * marked as leading, whether one voter reads as "1 voter", the option
 * repeater's 2..10 bounds, the pager's ends, and every check that stops a
 * malformed poll from being sent.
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

// ---------------------------------------------------------------------------
// Lift the Polls block out of the page
// ---------------------------------------------------------------------------

const MARK_START = '/* --------------------------------------------------------- Polls */';
const MARK_END = '/* --------------------------------------------------------- AI access (MCP) */';

const html = fs.readFileSync(PAGE, 'utf8');
const start = html.indexOf(MARK_START);
const end = html.indexOf(MARK_END);

// A clear failure here beats every test below failing for an unrelated reason:
// if someone moves or renames these sections, this is what says so.
assert.ok(
    start >= 0 && end > start,
    `could not find the Polls block in ${PAGE}. Both marker comments must be ` +
    `present and in order:\n  ${MARK_START}\n  ${MARK_END}`
);

const source = html.slice(start, end);

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/** The globals the Polls block expects the rest of the page to have declared. */
function freshContext(doc, fetchImpl) {
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        POLL_MIN_OPTIONS: 2,
        POLL_MAX_OPTIONS: 10,
        POLL_REFRESH_INTERVAL: 15000,
        pollsInited: false,
        pollsTimer: null,
        pollPage: { live: 1, past: 1 },
        pollExclusions: [],
        askConfirm: async () => true,
        // Runs the callback at once: the shim has no frames, and what matters
        // is the width the bar ends up on.
        requestAnimationFrame: fn => fn(),
        setTimeout: () => 0,
        clearTimeout: () => {},
        setInterval: () => 1,
        clearInterval: () => {},
        Date, Math, JSON, Set, Map, Array, Object, Number, String, Boolean,
        isFinite, encodeURIComponent,
        fetch: (...args) => ctx._fetch(...args),
        _fetch: fetchImpl || (() => { throw new Error('no fetch stub set'); }),
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    return ctx;
}

/** Just the markup the Polls code reaches for, matching rdadmin.html's ids. */
function buildPage() {
    const doc = createDocument();

    const add = (parent, tag, id, cls) => {
        const el = doc.createElement(tag);
        if (id) el.id = id;
        if (cls) el.className = cls;
        parent.appendChild(el);
        return el;
    };

    add(doc.body, 'div', 'poll-alert');

    const form = add(doc.body, 'form', 'pollCreateForm');

    const kinds = ['poll', 'form'].map(value => {
        const radio = add(form, 'input', null, 'pollKind');
        radio.value = value;
        radio.checked = value === 'poll';
        return radio;
    });
    // What the browser's reset does to the parts these tests read: the type
    // goes back to its default. Without this the shim has no reset at all, and
    // the success path of submitPoll would throw before it cleared anything.
    form.reset = () => kinds.forEach(radio => { radio.checked = radio.value === 'poll'; });

    add(form, 'label', 'pollTitleLabel').textContent = 'Question';
    add(form, 'input', 'pollTitle').value = '';
    add(form, 'textarea', 'pollDescription').value = '';
    add(form, 'select', 'pollDuration').value = '3d';

    const single = add(form, 'div', 'pollSingleFields');
    add(single, 'div', 'pollOptions');
    add(single, 'button', 'pollAddOption');
    add(single, 'p', 'pollOptionCount');
    add(single, 'input', 'pollAllowMultiple').checked = false;

    const fields = add(form, 'div', 'pollFormFields');
    fields.hidden = true;
    add(fields, 'div', 'pollQuestions');
    add(fields, 'button', 'pollAddQuestion');
    add(fields, 'p', 'pollQuestionCount');

    for (const value of ['everyone', 'admins', 'members', 'ogs']) {
        const box = add(form, 'input', null, 'pollAudience');
        box.value = value;
        box.checked = value === 'members';
    }
    add(form, 'p', 'pollAudienceNote');

    add(form, 'div', 'pollExcludeChips', 'poll-chips');
    const wrap = add(form, 'div', null, 'poll-typeahead');
    add(wrap, 'input', 'pollExclude');
    add(wrap, 'ul', 'pollExcludeList').hidden = true;
    add(form, 'button', 'pollCreateBtn');

    for (const [listId, pagerId, kind] of [
        ['pollsLive', 'pollsLivePager', 'live'],
        ['pollsPast', 'pollsPastPager', 'past'],
    ]) {
        add(doc.body, 'div', listId, 'poll-list');
        const pager = add(doc.body, 'div', pagerId, 'poll-pager');
        for (const step of ['-1', '1']) {
            const btn = doc.createElement('button');
            btn.setAttribute('data-poll-page', kind);
            btn.setAttribute('data-poll-step', step);
            pager.appendChild(btn);
        }
        const label = doc.createElement('span');
        label.setAttribute('data-poll-label', kind);
        pager.appendChild(label);
    }

    return doc;
}

function setup(fetchImpl) {
    const doc = buildPage();
    const ctx = freshContext(doc, fetchImpl);
    return {
        doc,
        ctx,
        // pollAlert is the real function; read its output back rather than
        // stubbing, so the message a person would see is what is asserted.
        alertText: () => doc.getElementById('poll-alert').textContent,
    };
}

/** A poll shaped the way the API sends one. */
const poll = (over = {}) => Object.assign({
    id: 1,
    title: 'New spawn build?',
    description: null,
    allowMultiple: false,
    live: true,
    endedEarly: false,
    closesAt: new Date(Date.now() + 86400000).toISOString(),
    endedAt: null,
    audienceLabels: ['Members'],
    excludedCount: 0,
    voters: 3,
    totalVotes: 3,
    options: [
        { id: 10, label: 'Medieval', votes: 2, percent: 66.7, leading: true },
        { id: 11, label: 'Modern', votes: 1, percent: 33.3, leading: false },
    ],
}, over);

// ---------------------------------------------------------------------------
// Remaining time
// ---------------------------------------------------------------------------

test('remaining time reads in days, hours and minutes', () => {
    const { ctx } = setup();
    // Half a minute of slack: the display floors, so a target of exactly four
    // hours lands on "3h" if any time at all passes before the call.
    const at = ms => new Date(Date.now() + ms + 30000).toISOString();

    assert.equal(ctx.pollRemaining(at(2 * 86400000 + 4 * 3600000)), '2d 4h');
    assert.equal(ctx.pollRemaining(at(3 * 86400000)), '3d', 'whole days drop a zero hour');
    assert.equal(ctx.pollRemaining(at(3 * 3600000 + 20 * 60000)), '3h 20m');
    assert.equal(ctx.pollRemaining(at(43 * 60000)), '43m');
});

test('a poll about to close never reads as a negative time', () => {
    const { ctx } = setup();

    assert.equal(ctx.pollRemaining(new Date(Date.now() + 20000).toISOString()), 'under a minute');
    assert.equal(ctx.pollRemaining(new Date(Date.now() - 60000).toISOString()), 'closing');
    assert.equal(ctx.pollRemaining('not a date'), 'closing', 'an unparseable date must not print NaN');
});

// ---------------------------------------------------------------------------
// The option repeater
// ---------------------------------------------------------------------------

test('the option list starts at the minimum and cannot go below it', () => {
    const { doc, ctx } = setup();
    ctx.resetPollOptions();

    const rows = doc.querySelectorAll('.poll-option-row');
    assert.equal(rows.length, 2);
    for (const row of rows) {
        assert.ok(
            row.querySelector('.poll-option-remove').disabled,
            'remove must be switched off at the minimum'
        );
    }
});

test('options grow to ten and no further', () => {
    const { doc, ctx } = setup();
    ctx.resetPollOptions();
    const list = doc.getElementById('pollOptions');

    for (let i = 2; i < 10; i++) {
        list.appendChild(ctx.pollOptionRow());
        ctx.syncPollOptions();
    }

    assert.equal(doc.querySelectorAll('.poll-option-row').length, 10);
    assert.ok(doc.getElementById('pollAddOption').disabled, 'add must be off at ten');
    assert.equal(doc.getElementById('pollOptionCount').textContent, '10 options is the maximum.');

    doc.querySelectorAll('.poll-option-row')[0].remove();
    ctx.syncPollOptions();
    assert.ok(!doc.getElementById('pollAddOption').disabled, 'add returns below the cap');
    assert.equal(doc.getElementById('pollOptionCount').textContent, '9 of 10 options.');
});

test('removing a row re-locks the controls at the floor', () => {
    const { doc, ctx } = setup();
    ctx.resetPollOptions();

    doc.getElementById('pollOptions').appendChild(ctx.pollOptionRow());
    ctx.syncPollOptions();
    for (const btn of doc.querySelectorAll('.poll-option-remove')) {
        assert.ok(!btn.disabled, 'three rows are all removable');
    }

    doc.querySelectorAll('.poll-option-remove')[0].dispatch('click');
    assert.equal(doc.querySelectorAll('.poll-option-row').length, 2, 'the click removes a row');
    for (const btn of doc.querySelectorAll('.poll-option-remove')) {
        assert.ok(btn.disabled, 'and the floor locks again');
    }
});

// ---------------------------------------------------------------------------
// The exclusion picker
// ---------------------------------------------------------------------------

test('chips add, render and remove by name', () => {
    const { doc, ctx } = setup();

    ctx.choosePollExclusion('Joe');
    ctx.choosePollExclusion('MapiccOnMC');
    assert.deepEqual(ctx.pollExclusions, ['Joe', 'MapiccOnMC']);
    assert.equal(doc.querySelectorAll('.poll-chip').length, 2);

    ctx.choosePollExclusion('Joe');
    assert.equal(ctx.pollExclusions.length, 2, 'the same person twice is still one exclusion');

    doc.querySelectorAll('.poll-chip button')[0].dispatch('click');
    assert.deepEqual(ctx.pollExclusions, ['MapiccOnMC'], 'the right chip is removed');
    assert.equal(doc.querySelectorAll('.poll-chip').length, 1);
});

// ---------------------------------------------------------------------------
// The audience note
// ---------------------------------------------------------------------------

test('ticking Everyone alongside a narrower group says so', () => {
    const { doc, ctx } = setup();
    const box = value => doc.querySelectorAll('.pollAudience').find(b => b.value === value);

    box('everyone').checked = true;
    ctx.syncPollAudienceNote();

    const note = doc.getElementById('pollAudienceNote');
    assert.match(note.textContent, /no difference/);
    assert.match(note.className, /warn/);

    box('members').checked = false;
    ctx.syncPollAudienceNote();
    assert.equal(note.textContent, '', 'Everyone on its own is unremarkable');
});

test('a poll nobody can vote on is called out', () => {
    const { doc, ctx } = setup();
    for (const box of doc.querySelectorAll('.pollAudience')) box.checked = false;

    ctx.syncPollAudienceNote();
    const note = doc.getElementById('pollAudienceNote');
    assert.match(note.textContent, /Nobody can vote/);
    assert.match(note.className, /warn/);
});

// ---------------------------------------------------------------------------
// Rendering a poll
// ---------------------------------------------------------------------------

test('a live poll shows its remaining time and an End early button', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll());

    assert.match(card.querySelector('.poll-state').textContent, /Live/);
    assert.match(card.querySelector('.poll-state').textContent, /closes in/);
    assert.ok(card.querySelector('.poll-end-btn'), 'a live poll can be ended');
});

test('a permanent poll says so rather than showing a countdown', () => {
    const { ctx } = setup();

    assert.equal(
        ctx.renderPoll(poll({ closesAt: null })).querySelector('.poll-state').textContent,
        '● Live · permanent'
    );
});

test('a finished poll loses the End button and says how it finished', () => {
    const { ctx } = setup();
    const at = new Date('2026-08-20T10:00:00Z').toISOString();

    const early = ctx.renderPoll(poll({ live: false, endedEarly: true, endedAt: at }));
    assert.match(early.querySelector('.poll-state').textContent, /^Ended early/);
    assert.ok(!early.querySelector('.poll-end-btn'), 'a closed poll cannot be ended again');

    const expired = ctx.renderPoll(poll({ live: false, endedAt: null, closesAt: at }));
    assert.match(expired.querySelector('.poll-state').textContent, /^Closed/);
});

test('the leading option is marked and the others are not', () => {
    const { ctx } = setup();
    const rows = ctx.renderPoll(poll()).querySelectorAll('.poll-bar-row');

    assert.ok(rows[0].classList.contains('leading'));
    assert.ok(!rows[1].classList.contains('leading'));
});

test('bars land on their percentage and carry the vote count', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll());

    assert.equal(card.querySelectorAll('.poll-bar-fill')[0].style.width, '66.7%');
    assert.equal(card.querySelectorAll('.poll-bar-fill')[1].style.width, '33.3%');
    assert.equal(card.querySelectorAll('.poll-bar-count')[0].textContent, '66.7%  (2)');
});

test('nothing leads a poll where every option is on zero', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({
        voters: 0,
        totalVotes: 0,
        options: [
            { id: 10, label: 'Medieval', votes: 0, percent: 0, leading: false },
            { id: 11, label: 'Modern', votes: 0, percent: 0, leading: false },
        ],
    }));

    for (const row of card.querySelectorAll('.poll-bar-row')) {
        assert.ok(!row.classList.contains('leading'));
    }
    assert.match(card.querySelector('.poll-meta').textContent, /0 voters/);
});

test('one voter is a voter, not voters', () => {
    const { ctx } = setup();

    assert.match(ctx.renderPoll(poll({ voters: 1 })).querySelector('.poll-meta').textContent, /1 voter ·/);
    assert.match(ctx.renderPoll(poll({ voters: 2 })).querySelector('.poll-meta').textContent, /2 voters/);
});

/// Anonymity is not a promise a result this small can keep, and the card has
/// to say so rather than imply otherwise.
test('a result too small to hide anyone admits it', () => {
    const { ctx } = setup();
    const meta = voters => ctx.renderPoll(poll({ voters })).querySelector('.poll-meta').textContent;

    assert.match(meta(1), /identifies them/, 'a one-voter poll must not imply anonymity');
    assert.doesNotMatch(meta(40), /identifies them/, 'a real poll should not carry the warning');
    assert.doesNotMatch(meta(0), /identifies them/, 'nobody has voted, so nobody is identified');
});

test('a multi-answer poll explains why its bars can exceed one hundred', () => {
    const { ctx } = setup();
    const meta = allowMultiple =>
        ctx.renderPoll(poll({ allowMultiple })).querySelector('.poll-meta').textContent;

    assert.match(meta(true), /exceed 100%/);
    assert.doesNotMatch(meta(false), /exceed 100%/, 'a single-answer poll needs no such note');
});

test('the exclusion count shows only when there is one', () => {
    const { ctx } = setup();
    const meta = excludedCount =>
        ctx.renderPoll(poll({ excludedCount })).querySelector('.poll-meta').textContent;

    assert.match(meta(2), /2 excluded/);
    assert.doesNotMatch(meta(0), /excluded/);
});

/// Titles and option labels are typed by people. The panel has no escaping
/// helper, so this pins the choice to build these nodes with textContent.
test('a title containing markup is text, not markup', () => {
    const { ctx } = setup();
    const nasty = '<img src=x onerror=alert(1)>';
    const card = ctx.renderPoll(poll({ title: nasty, description: nasty }));

    assert.equal(card.querySelector('.poll-card-title').textContent, nasty);
    assert.equal(card.querySelector('.poll-card-title').innerHTML, '', 'never parsed as HTML');
    assert.equal(card.querySelector('.poll-desc').innerHTML, '');
});

// ---------------------------------------------------------------------------
// Description clamping
// ---------------------------------------------------------------------------

test('a description that fits gets no Show more toggle', () => {
    const { doc, ctx } = setup();
    const box = doc.getElementById('pollsLive');
    box.appendChild(ctx.renderPoll(poll({ description: 'Short.' })));

    const desc = box.querySelector('.poll-desc');
    desc.scrollHeight = 40;
    desc.clientHeight = 40;

    ctx.attachPollDescToggles(box);
    assert.equal(box.querySelectorAll('.poll-more').length, 0, 'nothing was cut off');
});

test('a clamped description gets a toggle that opens and closes it', () => {
    const { doc, ctx } = setup();
    const box = doc.getElementById('pollsLive');
    box.appendChild(ctx.renderPoll(poll({ description: 'A very long brief.' })));

    const desc = box.querySelector('.poll-desc');
    desc.scrollHeight = 300;
    desc.clientHeight = 60;
    assert.ok(desc.classList.contains('clamped'), 'starts clamped');

    ctx.attachPollDescToggles(box);
    const toggle = box.querySelector('.poll-more');
    assert.ok(toggle, 'an overflowing description needs a toggle');
    assert.equal(toggle.textContent, 'Show more');

    toggle.dispatch('click');
    assert.ok(!desc.classList.contains('clamped'), 'opens in full');
    assert.equal(toggle.textContent, 'Show less');

    toggle.dispatch('click');
    assert.ok(desc.classList.contains('clamped'), 'and closes again');
    assert.equal(toggle.textContent, 'Show more');
});

test('a poll with no description renders no description element at all', () => {
    const { ctx } = setup();
    assert.equal(ctx.renderPoll(poll()).querySelectorAll('.poll-desc').length, 0);
});

// ---------------------------------------------------------------------------
// The pager
// ---------------------------------------------------------------------------

function pagerFetch(page, pages, polls = []) {
    return async () => ({ ok: true, json: async () => ({ polls, page, pages, total: pages * 10 }) });
}

test('the pager hides itself when everything fits on one page', async () => {
    const { doc, ctx } = setup(pagerFetch(1, 1));
    await ctx.loadPolls('live');

    assert.ok(doc.getElementById('pollsLivePager').hidden, 'one page needs no control');
});

test('Previous is off on the first page and Next on the last', async () => {
    let { doc, ctx } = setup(pagerFetch(1, 3));
    await ctx.loadPolls('past');

    let pager = doc.getElementById('pollsPastPager');
    assert.ok(!pager.hidden, 'three pages need the control');
    assert.equal(pager.querySelector('[data-poll-label="past"]').textContent, 'Page 1 of 3');
    assert.ok(pager.querySelector('[data-poll-step="-1"]').disabled, 'no page before the first');
    assert.ok(!pager.querySelector('[data-poll-step="1"]').disabled);

    ({ doc, ctx } = setup(pagerFetch(3, 3)));
    ctx.pollPage.past = 3;
    await ctx.loadPolls('past');

    pager = doc.getElementById('pollsPastPager');
    assert.ok(!pager.querySelector('[data-poll-step="-1"]').disabled);
    assert.ok(pager.querySelector('[data-poll-step="1"]').disabled, 'no page after the last');
});

test('an empty section says which one it is', async () => {
    let { doc, ctx } = setup(pagerFetch(1, 1));
    await ctx.loadPolls('live');
    assert.equal(doc.getElementById('pollsLive').querySelector('.poll-empty').textContent, 'No live polls.');

    ({ doc, ctx } = setup(pagerFetch(1, 1)));
    await ctx.loadPolls('past');
    assert.equal(doc.getElementById('pollsPast').querySelector('.poll-empty').textContent, 'No past polls yet.');
});

test('a failed load says so rather than leaving stale results up', async () => {
    const { doc, ctx } = setup(async () => ({
        ok: false,
        status: 500,
        json: async () => ({ error: 'boom' }),
    }));

    await ctx.loadPolls('live');
    assert.equal(
        doc.getElementById('pollsLive').querySelector('.poll-empty').textContent,
        'Could not load live polls.'
    );
});

test('the page the server settled on is the one the control shows', async () => {
    const { doc, ctx } = setup(pagerFetch(2, 2));
    ctx.pollPage.live = 99;

    await ctx.loadPolls('live');
    assert.equal(ctx.pollPage.live, 2, 'follow the server rather than stay past the end');
    assert.equal(
        doc.getElementById('pollsLivePager').querySelector('[data-poll-label="live"]').textContent,
        'Page 2 of 2'
    );
});

// ---------------------------------------------------------------------------
// Creating a poll
// ---------------------------------------------------------------------------

/** Fills the form, submits it, and reports what reached the network. */
async function submit(over = {}) {
    let sent = null;
    const { doc, ctx, alertText } = setup(async (url, init) => {
        sent = JSON.parse(init.body);
        return { ok: true, json: async () => ({ id: 7 }) };
    });

    ctx.resetPollOptions();
    doc.getElementById('pollTitle').value =
        over.title !== undefined ? over.title : 'New spawn build?';
    doc.getElementById('pollDescription').value = over.description || '';

    const options = over.options || ['Medieval', 'Modern'];
    const list = doc.getElementById('pollOptions');
    while (list.querySelectorAll('.poll-option-row').length < options.length) {
        list.appendChild(ctx.pollOptionRow());
    }
    doc.querySelectorAll('#pollOptions .poll-option').forEach((input, i) => {
        input.value = options[i] !== undefined ? options[i] : '';
    });

    if (over.audiences) {
        for (const box of doc.querySelectorAll('.pollAudience')) {
            box.checked = over.audiences.includes(box.value);
        }
    }

    await ctx.submitPoll({ preventDefault() {} });
    return { sent, alert: alertText(), ctx, doc };
}

test('a well-formed poll is sent as the API expects it', async () => {
    const { sent } = await submit();

    assert.equal(sent.title, 'New spawn build?');
    assert.deepEqual(sent.options, ['Medieval', 'Modern']);
    assert.equal(sent.duration, '3d');
    assert.deepEqual(sent.audiences, ['members']);
    assert.equal(sent.allowMultiple, false);
    assert.deepEqual(sent.exclusions, []);
    assert.equal(sent.description, null, 'an empty description is null, not an empty string');
});

test('a poll with no question is never sent', async () => {
    const { sent, alert } = await submit({ title: '   ' });

    assert.equal(sent, null, 'nothing should reach the server');
    assert.match(alert, /question/);
});

test('a blank option stops the submission rather than being dropped', async () => {
    const { sent, alert } = await submit({ options: ['Medieval', '   '] });

    assert.equal(sent, null);
    assert.match(alert, /every option/);
});

test('two options that say the same thing are refused', async () => {
    const { sent, alert } = await submit({ options: ['Medieval', 'medieval'] });

    assert.equal(sent, null);
    assert.match(alert, /Two options both say/);
});

test('a poll with no audience is refused before it is sent', async () => {
    const { sent, alert } = await submit({ audiences: [] });

    assert.equal(sent, null);
    assert.match(alert, /who can vote/);
});

test('the form is cleared once a poll is open', async () => {
    const { ctx, doc } = await submit();

    assert.deepEqual(ctx.pollExclusions, [], 'exclusions must not carry into the next poll');
    assert.equal(doc.querySelectorAll('#pollOptions .poll-option-row').length, 2, 'options return to the floor');
    assert.equal(ctx.pollPage.live, 1, 'and the live list jumps to where the new poll is');
});

test('a server refusal is shown rather than swallowed', async () => {
    const { doc, ctx, alertText } = setup(async () => ({
        ok: false,
        status: 400,
        json: async () => ({ error: 'No such account: typo' }),
    }));

    ctx.resetPollOptions();
    doc.getElementById('pollTitle').value = 'New spawn build?';
    doc.querySelectorAll('#pollOptions .poll-option').forEach((input, i) => {
        input.value = ['Medieval', 'Modern'][i];
    });

    await ctx.submitPoll({ preventDefault() {} });
    assert.match(alertText(), /No such account: typo/, 'the reason must survive');
    assert.ok(!doc.getElementById('pollCreateBtn').disabled, 'the button must not stay stuck');
});

// ---------------------------------------------------------------------------
// Extending a poll
// ---------------------------------------------------------------------------

test('a timed live poll offers Add time, a permanent or closed one does not', () => {
    const { ctx } = setup();

    assert.ok(ctx.renderPoll(poll()).querySelector('.poll-extend-btn'));
    assert.ok(!ctx.renderPoll(poll({ closesAt: null })).querySelector('.poll-extend-btn'),
        'a permanent poll has no closing time to move');
    assert.ok(!ctx.renderPoll(poll({ live: false })).querySelector('.poll-extend-btn'),
        'a closed poll is not reopened from here');
    assert.ok(ctx.renderPoll(poll()).querySelector('.poll-end-btn'), 'End early is still there');
});

test('an extended poll says so, live or closed', () => {
    const { ctx } = setup();

    assert.match(ctx.renderPoll(poll({ extended: true })).querySelector('.poll-state').textContent,
        /· extended$/);
    assert.match(ctx.renderPoll(poll({ live: false, extended: true })).querySelector('.poll-state').textContent,
        /^Closed .* · extended$/);
    assert.doesNotMatch(ctx.renderPoll(poll()).querySelector('.poll-state').textContent, /extended/);
});

test('the amount picked survives the live list redrawing', () => {
    const { ctx } = setup();

    const select = ctx.renderPoll(poll()).querySelector('.poll-extend-by');
    assert.equal(select.value, '1d', 'one day by default');

    select.value = '7d';
    select.dispatch('change');

    assert.equal(ctx.renderPoll(poll()).querySelector('.poll-extend-by').value, '7d');
});

test('extending posts the amount and the closing time it was based on', async () => {
    let sent = null;
    let listed = 0;
    const subject = poll();

    const { ctx } = setup(async (url, init) => {
        if (init && init.method === 'POST') {
            sent = { url, body: JSON.parse(init.body) };
            return { ok: true, json: async () => poll({ extended: true }) };
        }
        listed++;
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });

    await ctx.extendPoll(subject, '3d', { disabled: false });

    assert.equal(sent.url, '/api/admin/polls/1/extend');
    assert.deepEqual(sent.body, { by: '3d', closesAt: subject.closesAt });
    assert.equal(listed, 1, 'the live list is redrawn');
});

test('declining the confirmation extends nothing', async () => {
    let called = false;
    const { ctx } = setup(async () => { called = true; return { ok: true, json: async () => ({}) }; });
    ctx.askConfirm = async () => false;

    await ctx.extendPoll(poll(), '1d', { disabled: false });
    assert.ok(!called);
});

test('a refused extension says why and frees the button', async () => {
    const { ctx, alertText } = setup(async (url, init) => {
        if (init && init.method === 'POST') {
            return {
                ok: false,
                status: 409,
                json: async () => ({ error: "This poll's closing time changed since you loaded it. Refresh and try again." }),
            };
        }
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });

    const button = { disabled: false };
    await ctx.extendPoll(poll(), '1d', button);

    assert.match(alertText(), /closing time changed/);
    assert.ok(!button.disabled, 'the button must not stay stuck');
});

// ---------------------------------------------------------------------------
// Shortening a poll
// ---------------------------------------------------------------------------

test('a timed live poll offers Take off time next to Add time, sharing one amount', () => {
    const { ctx } = setup();

    const card = ctx.renderPoll(poll());
    assert.ok(card.querySelector('.poll-shorten-btn'));
    assert.equal(card.querySelectorAll('.poll-extend-by').length, 1, 'one amount for both buttons');
    assert.ok(!ctx.renderPoll(poll({ closesAt: null })).querySelector('.poll-shorten-btn'),
        'a permanent poll has no closing time to move');
    assert.ok(!ctx.renderPoll(poll({ live: false })).querySelector('.poll-shorten-btn'));
});

test('a shortened poll says so', () => {
    const { ctx } = setup();

    assert.match(ctx.renderPoll(poll({ shortened: true })).querySelector('.poll-state').textContent,
        /· shortened$/);
    assert.doesNotMatch(ctx.renderPoll(poll()).querySelector('.poll-state').textContent, /shortened/);
});

test('shortening posts the amount and the closing time to the shorten route', async () => {
    let sent = null;
    let listed = 0;
    const subject = poll(); // closes a day from now

    const { ctx, alertText } = setup(async (url, init) => {
        if (init && init.method === 'POST') {
            sent = { url, body: JSON.parse(init.body) };
            return { ok: true, json: async () => poll({ shortened: true }) };
        }
        listed++;
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });

    await ctx.shortenPoll(subject, '12h', { disabled: false });

    assert.equal(sent.url, '/api/admin/polls/1/shorten');
    assert.deepEqual(sent.body, { by: '12h', closesAt: subject.closesAt });
    assert.equal(listed, 1, 'the live list is redrawn');
    assert.match(alertText(), /Took off 12 hours/);
});

test('taking off more time than is left is refused before asking', async () => {
    let called = false;
    let asked = false;
    const { ctx, alertText } = setup(async () => { called = true; return { ok: true, json: async () => ({}) }; });
    ctx.askConfirm = async () => { asked = true; return true; };

    await ctx.shortenPoll(poll(), '1d', { disabled: false }); // closes in exactly a day

    assert.ok(!asked && !called);
    assert.match(alertText(), /end it early/);
});

test('a refused shortening says why and frees the button', async () => {
    const { ctx, alertText } = setup(async (url, init) => {
        if (init && init.method === 'POST') {
            return {
                ok: false,
                status: 409,
                json: async () => ({ error: 'That is more time than this poll has left.' }),
            };
        }
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });

    const button = { disabled: false };
    await ctx.shortenPoll(poll(), '1h', button);

    assert.match(alertText(), /more time than this poll has left/);
    assert.ok(!button.disabled, 'the button must not stay stuck');
});

// ---------------------------------------------------------------------------
// Ending a poll
// ---------------------------------------------------------------------------

test('ending a poll asks first, then refreshes both lists', async () => {
    let ended = false;
    let listed = 0;

    const { ctx } = setup(async (url, init) => {
        if (init && init.method === 'POST') {
            ended = true;
            return { ok: true, json: async () => ({}) };
        }
        listed++;
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });

    await ctx.endPoll(poll(), { disabled: false });

    assert.ok(ended, 'the end request should have been made');
    assert.equal(listed, 2, 'both lists are stale once a poll moves between them');
});

test('declining the confirmation ends nothing', async () => {
    let called = false;
    const { ctx } = setup(async () => {
        called = true;
        return { ok: true, json: async () => ({}) };
    });
    ctx.askConfirm = async () => false;

    await ctx.endPoll(poll(), { disabled: false });
    assert.ok(!called, 'saying no must not still end the poll');
});

// ---------------------------------------------------------------------------
// Deleting a poll
// ---------------------------------------------------------------------------

test('every poll can be deleted, live or closed', () => {
    const { ctx } = setup();

    assert.ok(ctx.renderPoll(poll()).querySelector('.poll-delete-btn'), 'a live poll');
    assert.ok(ctx.renderPoll(poll({ live: false, endedEarly: true })).querySelector('.poll-delete-btn'),
        'an ended poll');
    assert.ok(ctx.renderPoll(poll({ closesAt: null })).querySelector('.poll-delete-btn'),
        'a permanent poll');
});

test('deleting asks first, sends the panel header, then refreshes both lists', async () => {
    let sent = null;
    let listed = 0;
    let asked = null;

    const { ctx, alertText } = setup(async (url, init) => {
        if (init && init.method === 'DELETE') {
            sent = { url, init };
            return { ok: true, json: async () => ({ deleted: 1 }) };
        }
        listed++;
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });
    ctx.askConfirm = async opts => { asked = opts; return true; };

    await ctx.deletePoll(poll({ voters: 3 }), { disabled: false });

    assert.ok(asked && asked.danger, 'a delete is confirmed as a dangerous action');
    assert.match(asked.body, /3 voters' answers/, 'the confirmation says what is lost');
    assert.equal(sent.url, '/api/admin/polls/1');
    assert.equal(sent.init.headers['X-RD-Panel'], '1', 'the server refuses a delete without it');
    assert.equal(listed, 2, 'the poll may have been in either list');
    assert.equal(alertText(), 'Poll deleted.');
});

test('one voter reads as one voter in the delete confirmation', async () => {
    let asked = null;
    const { ctx } = setup(async () => ({ ok: true, json: async () => ({ polls: [] }) }));
    ctx.askConfirm = async opts => { asked = opts; return false; };

    await ctx.deletePoll(poll({ voters: 1 }), { disabled: false });
    assert.match(asked.body, /1 voter's answer/);
});

test('declining the confirmation deletes nothing', async () => {
    let called = false;
    const { ctx } = setup(async () => {
        called = true;
        return { ok: true, json: async () => ({}) };
    });
    ctx.askConfirm = async () => false;

    await ctx.deletePoll(poll(), { disabled: false });
    assert.ok(!called, 'saying no must not still delete the poll');
});

test('a refused delete says why, frees the button and redraws', async () => {
    let listed = 0;
    const { ctx, alertText } = setup(async (url, init) => {
        if (init && init.method === 'DELETE') {
            return { ok: false, status: 404, json: async () => ({ error: 'Poll not found' }) };
        }
        listed++;
        return { ok: true, json: async () => ({ polls: [], page: 1, pages: 1, total: 0 }) };
    });
    const button = { disabled: false };

    await ctx.deletePoll(poll(), button);

    assert.equal(alertText(), 'Poll not found');
    assert.equal(button.disabled, false);
    assert.equal(listed, 2, 'someone else may have deleted it; the lists should say so');
});

// ---------------------------------------------------------------------------
// Forms: the question builder
// ---------------------------------------------------------------------------

/** Flips the type switch to Form, as clicking the radio does. */
function chooseForm(doc, ctx) {
    for (const radio of doc.querySelectorAll('.pollKind')) radio.checked = radio.value === 'form';
    ctx.syncPollKind();
}

const questionCards = doc => doc.querySelectorAll('#pollQuestions .poll-question');

test('choosing Form swaps the options for a question builder', () => {
    const { doc, ctx } = setup();
    ctx.resetPollOptions();

    chooseForm(doc, ctx);

    assert.ok(doc.getElementById('pollSingleFields').hidden, 'the single question\'s options go');
    assert.ok(!doc.getElementById('pollFormFields').hidden, 'and the builder appears');
    assert.equal(doc.getElementById('pollTitleLabel').textContent, 'Title');
    assert.equal(doc.getElementById('pollCreateBtn').textContent, 'Open form');
    assert.equal(questionCards(doc).length, 1, 'starting with one question');

    for (const radio of doc.querySelectorAll('.pollKind')) radio.checked = radio.value === 'poll';
    ctx.syncPollKind();
    assert.ok(!doc.getElementById('pollSingleFields').hidden, 'and back again');
    assert.equal(doc.getElementById('pollTitleLabel').textContent, 'Question');
});

test('a question starts as a choice with two options', () => {
    const { doc, ctx } = setup();
    chooseForm(doc, ctx);
    const card = questionCards(doc)[0];

    assert.equal(card.querySelector('.poll-question-kind').value, 'choice');
    assert.ok(card.querySelector('.poll-question-required').checked, 'required by default');
    assert.equal(card.querySelectorAll('.poll-question-options .poll-option-row').length, 2);
    assert.ok(!card.querySelector('.poll-question-choices').hidden);
    assert.ok(card.querySelector('.poll-question-dates').hidden, 'no date window on a choice question');
});

test('a question\'s options grow to ten and its remove buttons lock at two', () => {
    const { doc, ctx } = setup();
    chooseForm(doc, ctx);
    const card = questionCards(doc)[0];
    const add = card.querySelector('.poll-question-add-option');

    for (const btn of card.querySelectorAll('.poll-option-remove')) assert.ok(btn.disabled);

    for (let i = 2; i < 10; i++) add.dispatch('click');
    assert.equal(card.querySelectorAll('.poll-question-options .poll-option-row').length, 10);
    assert.ok(add.disabled, 'add is off at ten');

    card.querySelectorAll('.poll-option-remove')[0].dispatch('click');
    assert.equal(card.querySelectorAll('.poll-question-options .poll-option-row').length, 9,
        'removing a question\'s option re-checks that question, not the poll\'s options');
    assert.ok(!add.disabled);
});

test('switching a question to a date shows its window, defaulting to the next month', () => {
    const { doc, ctx } = setup();
    chooseForm(doc, ctx);
    const card = questionCards(doc)[0];

    card.querySelector('.poll-question-kind').value = 'date';
    card.querySelector('.poll-question-kind').dispatch('change');

    assert.ok(card.querySelector('.poll-question-choices').hidden);
    assert.ok(!card.querySelector('.poll-question-dates').hidden);
    assert.equal(card.querySelector('.poll-question-min').value, ctx.pollLocalDate(0));
    assert.equal(card.querySelector('.poll-question-max').value, ctx.pollLocalDate(30));
    assert.match(card.querySelector('.poll-question-note').textContent, /\(31 days\)/);
    assert.equal(card.querySelector('.poll-question-multiple-label').textContent,
        'Allow picking several dates');
});

test('a date window that is inverted or too wide is called out as it is typed', () => {
    const { doc, ctx } = setup();
    chooseForm(doc, ctx);
    const card = questionCards(doc)[0];
    card.querySelector('.poll-question-kind').value = 'date';
    const min = card.querySelector('.poll-question-min');
    const max = card.querySelector('.poll-question-max');
    const note = card.querySelector('.poll-question-note');

    min.value = '2026-12-31';
    max.value = '2026-12-01';
    max.dispatch('input');
    assert.match(note.textContent, /before the earliest/);
    assert.match(note.className, /warn/);

    min.value = '2026-01-01';
    max.value = '2027-06-01';
    max.dispatch('input');
    assert.match(note.textContent, /at most 366 days/);

    max.value = '2026-01-01';
    max.dispatch('input');
    assert.match(note.textContent, /\(1 day\)/, 'a single day is a fine window');
    assert.doesNotMatch(note.className, /warn/);
});

test('questions run from one to ten', () => {
    const { doc, ctx } = setup();
    chooseForm(doc, ctx);

    assert.ok(questionCards(doc)[0].querySelector('.poll-question-remove').disabled,
        'the only question cannot be removed');

    for (let i = 1; i < 10; i++) ctx.addPollQuestion();
    assert.equal(questionCards(doc).length, 10);
    assert.ok(doc.getElementById('pollAddQuestion').disabled);
    assert.equal(doc.getElementById('pollQuestionCount').textContent, '10 questions is the maximum.');
    assert.equal(ctx.addPollQuestion(), null, 'an eleventh is not added');

    questionCards(doc)[3].querySelector('.poll-question-remove').dispatch('click');
    assert.equal(questionCards(doc).length, 9);
    assert.equal(questionCards(doc)[3].querySelector('.poll-question-number').textContent,
        'Question 4', 'the rest renumber');
});

// ---------------------------------------------------------------------------
// Forms: submitting
// ---------------------------------------------------------------------------

/** Builds a form of the given questions in the page, submits it, and reports
 *  what reached the network. Each question is { kind, prompt, options } or
 *  { kind: 'date', prompt, min, max }, with optional required/multiple. */
async function submitForm(questions, over = {}) {
    let sent = null;
    const { doc, ctx, alertText } = setup(async (url, init) => {
        sent = JSON.parse(init.body);
        return { ok: true, json: async () => ({ id: 9 }) };
    });

    ctx.resetPollOptions();
    chooseForm(doc, ctx);
    doc.getElementById('pollTitle').value = over.title !== undefined ? over.title : 'Season 9 launch';

    while (questionCards(doc).length < questions.length) ctx.addPollQuestion();
    questions.forEach((q, i) => {
        const card = questionCards(doc)[i];
        card.querySelector('.poll-question-prompt').value = q.prompt;
        card.querySelector('.poll-question-kind').value = q.kind || 'choice';
        if (q.required === false) card.querySelector('.poll-question-required').checked = false;
        if (q.multiple) card.querySelector('.poll-question-multiple').checked = true;
        if (q.kind === 'date') {
            card.querySelector('.poll-question-min').value = q.min;
            card.querySelector('.poll-question-max').value = q.max;
        } else {
            const rows = card.querySelector('.poll-question-options');
            while (rows.querySelectorAll('.poll-option-row').length < q.options.length) {
                card.querySelector('.poll-question-add-option').dispatch('click');
            }
            rows.querySelectorAll('.poll-option').forEach((input, j) => { input.value = q.options[j]; });
        }
        ctx.syncPollQuestion(card);
    });

    await ctx.submitPoll({ preventDefault() {} });
    return { sent, alert: alertText(), ctx, doc };
}

test('a form is sent with its questions, and none of a poll\'s fields', async () => {
    const { sent, alert } = await submitForm([
        { prompt: 'Modpack?', options: ['Heavy', 'Light'] },
        { kind: 'date', prompt: 'Launch day?', min: '2026-12-01', max: '2026-12-31' },
        { kind: 'date', prompt: 'Days you can make?', min: '2026-12-01', max: '2026-12-31',
          required: false, multiple: true },
    ]);

    assert.equal(alert, 'Form opened.');
    assert.equal(sent.kind, 'form');
    assert.equal(sent.title, 'Season 9 launch');
    assert.ok(!('options' in sent), 'a form has no top-level options');
    assert.ok(!('allowMultiple' in sent), 'multiple answers are per question');
    assert.deepEqual(sent.questions, [
        { kind: 'choice', prompt: 'Modpack?', required: true, allowMultiple: false,
          options: ['Heavy', 'Light'] },
        { kind: 'date', prompt: 'Launch day?', required: true, allowMultiple: false,
          minDate: '2026-12-01', maxDate: '2026-12-31' },
        { kind: 'date', prompt: 'Days you can make?', required: false, allowMultiple: true,
          minDate: '2026-12-01', maxDate: '2026-12-31' },
    ]);
});

test('a single poll says it is one', async () => {
    const { sent } = await submit();
    assert.equal(sent.kind, 'poll');
    assert.ok(!('questions' in sent));
});

test('a form with no title is never sent', async () => {
    const { sent, alert } = await submitForm([{ prompt: 'Q', options: ['A', 'B'] }], { title: ' ' });
    assert.equal(sent, null);
    assert.match(alert, /form a title/);
});

test('a form\'s ordinary mistakes are caught before sending, naming the question', async () => {
    const cases = [
        [[{ prompt: '  ', options: ['A', 'B'] }], /Question 1 is blank/],
        [[{ prompt: 'Q', options: ['A', 'B'] }, { prompt: 'q', options: ['C', 'D'] }],
            /Question 2 repeats/],
        [[{ prompt: 'Q', options: ['A', ' '] }], /Question 1: fill in every option/],
        [[{ prompt: 'Q', options: ['A', 'a'] }], /Question 1: two options both say/],
        [[{ kind: 'date', prompt: 'When?', min: '', max: '2026-12-31' }],
            /needs an earliest and a latest date/],
        [[{ kind: 'date', prompt: 'When?', min: '2026-12-31', max: '2026-12-01' }],
            /latest date is before the earliest/],
        [[{ kind: 'date', prompt: 'When?', min: '2026-01-01', max: '2027-06-01' }],
            /at most 366 days/],
    ];

    for (const [questions, message] of cases) {
        const { sent, alert } = await submitForm(questions);
        assert.equal(sent, null, `should not send: ${message}`);
        assert.match(alert, message);
    }
});

test('the builder returns to a single question once a form is open', async () => {
    const { doc, ctx } = await submitForm([
        { prompt: 'Q1', options: ['A', 'B'] },
        { prompt: 'Q2', options: ['C', 'D'] },
    ]);

    assert.equal(ctx.pollKind(), 'poll', 'the type resets');
    assert.ok(!doc.getElementById('pollSingleFields').hidden);
    assert.ok(doc.getElementById('pollFormFields').hidden);
    assert.equal(questionCards(doc).length, 1, 'and the next form starts from one question');
    assert.equal(questionCards(doc)[0].querySelector('.poll-question-prompt').value, '');
});

// ---------------------------------------------------------------------------
// Forms: results
// ---------------------------------------------------------------------------

const form = (over = {}) => poll(Object.assign({
    kind: 'form',
    title: 'Season 9 launch',
    voters: 4,
    options: [],
    questions: [
        { id: 1, kind: 'choice', prompt: 'Modpack?', required: true, allowMultiple: false,
          answered: 4, dates: [],
          options: [
              { id: 10, label: 'Heavy', votes: 3, percent: 75, leading: true },
              { id: 11, label: 'Light', votes: 1, percent: 25, leading: false },
          ] },
        { id: 2, kind: 'date', prompt: 'Launch day?', required: true, allowMultiple: false,
          minDate: '2026-12-01', maxDate: '2026-12-31', answered: 4, options: [],
          dates: [
              { date: '2026-12-05', votes: 3, percent: 75, leading: true },
              { date: '2026-12-12', votes: 1, percent: 25, leading: false },
          ] },
        { id: 3, kind: 'date', prompt: 'Backup day?', required: false, allowMultiple: true,
          minDate: '2026-12-01', maxDate: '2026-12-31', answered: 0, options: [], dates: [] },
    ],
}, over));

test('a form shows each question with its own results', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(form());
    const blocks = card.querySelectorAll('.poll-q-result');

    assert.equal(blocks.length, 3);
    assert.equal(blocks[0].querySelector('.poll-q-title').textContent, '1. Modpack?');
    assert.equal(blocks[0].querySelectorAll('.poll-bar-row').length, 2);
    assert.ok(blocks[0].querySelectorAll('.poll-bar-row')[0].classList.contains('leading'));

    const dates = blocks[1].querySelectorAll('.poll-bar-row');
    assert.equal(dates.length, 2, 'one bar per date somebody picked');
    assert.match(dates[0].querySelector('.poll-bar-name').textContent, /5/);
    assert.match(dates[0].querySelector('.poll-bar-name').textContent, /Dec/);
    assert.equal(dates[0].querySelector('.poll-bar-fill').style.width, '75%');

    assert.match(blocks[2].querySelector('.poll-q-meta').textContent, /optional/);
    assert.match(blocks[2].querySelector('.poll-q-meta').textContent, /0 answered/);
    assert.equal(blocks[2].querySelector('.poll-empty').textContent, 'No dates picked yet.');
});

test('a form counts respondents and says how many questions it has', () => {
    const { ctx } = setup();
    const meta = ctx.renderPoll(form()).querySelector('.poll-meta').textContent;

    assert.match(meta, /^Form · 3 questions/);
    assert.match(meta, /4 respondents/);
    assert.match(meta, /of the people who answered it/);
    assert.match(ctx.renderPoll(form({ voters: 1 })).querySelector('.poll-meta').textContent,
        /1 respondent ·/);
});

test('a form has no bars of its own outside its questions', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(form());
    const outside = card.querySelectorAll('.poll-bar-row').length -
        card.querySelectorAll('.poll-q-result .poll-bar-row').length;
    assert.equal(outside, 0);
});

/// A date has no time zone. Read as a UTC instant and drawn in local time, the
/// 5th becomes the 4th for everyone west of Greenwich.
test('a date reads as the same day in every time zone', () => {
    const before = process.env.TZ;
    try {
        for (const zone of ['America/Los_Angeles', 'Pacific/Auckland', 'UTC']) {
            process.env.TZ = zone;
            const { ctx } = setup();
            assert.match(ctx.pollDay('2026-12-05'), /\b5\b/, `in ${zone}`);
            assert.doesNotMatch(ctx.pollDay('2026-12-05'), /\b4\b|\b6\b/, `in ${zone}`);
        }
    } finally {
        if (before === undefined) delete process.env.TZ; else process.env.TZ = before;
    }
});

test('a title or question containing markup is text, not markup', () => {
    const { ctx } = setup();
    const nasty = '<img src=x onerror=alert(1)>';
    const f = form();
    f.questions[0].prompt = nasty;
    const card = ctx.renderPoll(f);

    assert.equal(card.querySelector('.poll-q-title').textContent, `1. ${nasty}`);
    assert.equal(card.querySelector('.poll-q-title').innerHTML, '');
});

test('deleting a form says whose answers go with it', async () => {
    let asked = null;
    const { ctx } = setup(async () => ({ ok: true, json: async () => ({ polls: [] }) }));
    ctx.askConfirm = async opts => { asked = opts; return false; };

    await ctx.deletePoll(form({ voters: 4 }), { disabled: false });
    assert.match(asked.body, /4 respondents' answers/);
});
