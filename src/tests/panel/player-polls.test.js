'use strict';
/*
 * The player-facing polls page (private/polls.html), run against the DOM shim.
 *
 * This is the page everyone on the server actually touches, so what is pinned
 * here is what a voter sees and does: which controls a poll offers in each
 * state, that results stay hidden until you answer, that the vote request
 * carries the right body, and that a failure says so rather than looking like
 * a successful vote.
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

const PAGE = path.join(__dirname, '..', '..', 'private', 'polls.html');

// ---------------------------------------------------------------------------
// Lift the page's script
// ---------------------------------------------------------------------------

const html = fs.readFileSync(PAGE, 'utf8');
const open = html.indexOf('<script>');
const close = html.lastIndexOf('</script>');

assert.ok(
    open >= 0 && close > open,
    `could not find a <script> block in ${PAGE}`
);

const source = html.slice(open + '<script>'.length, close);

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/**
 * The page calls load() as soon as it is evaluated. Its fetch is left pending
 * for ever so that first call never reaches the DOM, and each test then drives
 * load() itself with a stub it controls -- otherwise the boot call could land
 * after a test's own and overwrite what was just asserted.
 */
function setup() {
    const doc = buildPage();
    const ctx = {
        document: doc,
        console: { error() {}, warn() {}, log() {} },
        window: {
            matchMedia: () => ({ matches: true }),
            addEventListener() {},
            innerWidth: 1200,
            innerHeight: 800,
            devicePixelRatio: 1,
        },
        requestAnimationFrame: fn => fn(),
        setTimeout: () => 0,
        clearTimeout: () => {},
        // Held rather than dropped: the page's only interval is the countdown,
        // and what it does when a poll runs out is worth driving from a test
        // instead of waiting half a minute for.
        setInterval: fn => { ctx._tick = fn; return 1; },
        clearInterval: () => {},
        Promise, Date, Math, JSON, Number, String, Boolean, Array, Object, isFinite,
        _fetch: () => new Promise(() => {}),
        fetch: (...args) => ctx._fetch(...args),
    };
    ctx.globalThis = ctx;
    vm.createContext(ctx);
    vm.runInContext(source, ctx);

    return { doc, ctx };
}

/** Only the ids and containers the page's script reaches for. */
function buildPage() {
    const doc = createDocument();

    const add = (parent, tag, id, cls) => {
        const el = doc.createElement(tag);
        if (id) el.id = id;
        if (cls) el.className = cls;
        parent.appendChild(el);
        return el;
    };

    const who = add(doc.body, 'span', 'who', 'who');
    who.hidden = true;
    add(who, 'strong', 'who-name');

    add(doc.body, 'span', 'open-tally');
    add(doc.body, 'span', 'past-tally');
    add(doc.body, 'div', 'open-polls', 'polls');
    add(doc.body, 'div', 'past-polls', 'polls');

    const toast = add(doc.body, 'div', 'toast');
    add(toast, 'svg', null, 'tick');
    add(toast, 'span', 'toast-text');

    return doc;
}

const DAY = 86400000;

/** Lets a load() the page started on its own finish before anything is read. */
const settled = () => new Promise(resolve => setImmediate(resolve));

/** A poll shaped the way /api/polls returns one. */
const poll = (over = {}) => Object.assign({
    id: 1,
    title: 'What should Season 9 be?',
    description: null,
    allowMultiple: false,
    live: true,
    endedEarly: false,
    closesAt: new Date(Date.now() + 2 * DAY).toISOString(),
    endedAt: null,
    audienceLabels: ['Members'],
    voters: 84,
    selected: [],
    canVote: true,
    options: [
        { id: 11, label: 'Heavy modpack', votes: 31, percent: 36.9 },
        { id: 12, label: 'Close to vanilla', votes: 53, percent: 63.1 },
    ],
}, over);

/** A fetch stub answering the page's two listing calls. */
function listing(live = [], past = [], you = 'Joe') {
    return async url => ({
        ok: true,
        json: async () => ({ polls: String(url).includes('past') ? past : live, you }),
    });
}

// ---------------------------------------------------------------------------
// Remaining time
// ---------------------------------------------------------------------------

test('remaining time reads in days, hours and minutes', () => {
    const { ctx } = setup();
    // Half a minute of slack: the display floors, so a target of exactly four
    // hours lands on "3h" if any time passes before the call.
    const at = ms => new Date(Date.now() + ms + 30000).toISOString();

    assert.equal(ctx.remaining(at(2 * DAY + 4 * 3600000)), '2d 4h');
    assert.equal(ctx.remaining(at(3 * DAY)), '3d');
    assert.equal(ctx.remaining(at(3 * 3600000 + 20 * 60000)), '3h 20m');
    assert.equal(ctx.remaining(at(43 * 60000)), '43m');
});

test('a poll about to close never reads as a negative time', () => {
    const { ctx } = setup();

    assert.equal(ctx.remaining(new Date(Date.now() + 20000).toISOString()), 'under a minute');
    assert.equal(ctx.remaining(new Date(Date.now() - 60000).toISOString()), 'closing');
    assert.equal(ctx.remaining('not a date'), 'closing', 'an unparseable date must not print NaN');
});

// ---------------------------------------------------------------------------
// Running out of time
//
// `live` is the API's answer from the moment it replied. This page can be left
// open for hours -- or overnight -- past a poll's closing time, and none of
// what follows may depend on a fresh response to notice.
// ---------------------------------------------------------------------------

test('a poll past its closing time is not open, whatever the response said', () => {
    const { ctx } = setup();

    const gone = new Date(Date.now() - 2 * DAY).toISOString();
    assert.ok(!ctx.stillOpen(poll({ live: true, closesAt: gone })), 'its day is up');
    assert.ok(ctx.stillOpen(poll()), 'two days left');

    // Ended by hand, or ended by the clock: either way the API says so, and a
    // closing time still ahead does not reopen it.
    assert.ok(!ctx.stillOpen(poll({ live: false })));

    // No closing time at all is a permanent poll, which only a person ends.
    assert.ok(ctx.stillOpen(poll({ closesAt: null })));
});

test('a poll that ran out while the page sat open loses its ballot', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({ live: true, canVote: true, closesAt: new Date(Date.now() - DAY).toISOString() }));

    assert.equal(card.dataset.state, 'closed', 'not "open" an hour after it closed');
    assert.match(card.querySelector('.state').textContent, /Closed/);
    assert.ok(!card.querySelector('.btn-vote'), 'a vote here would be refused by the API');
    assert.equal(card.querySelectorAll('.choice').length, 0);
    assert.equal(card.querySelectorAll('.result').length, 2, 'the result is what is left to show');
});

/// The reported symptom: the countdown ran past zero and printed the word it
/// falls back to with " left" glued on, while the badge still read Open.
test('no poll ever reads "closing left"', () => {
    const { ctx } = setup();

    const ran_out = ctx.renderPoll(poll({ closesAt: new Date(Date.now() - DAY).toISOString() }));
    assert.doesNotMatch(ran_out.querySelector('.meta').textContent, /closing left/);

    const permanent = ctx.renderPoll(poll({ closesAt: null }));
    assert.doesNotMatch(permanent.querySelector('.meta').textContent, /closing left/);
    assert.equal(permanent.querySelector('.meta').textContent, 'no closing time',
        'a poll with no closing time is not a poll about to close');
    assert.ok(permanent.querySelector('.btn-vote'), 'and it is still answerable');

    // The display floors, so a poll two days out reads "2d" or "1d 23h"
    // depending on how much of this millisecond has gone; what is pinned is
    // that it counts down and says what the time is left of.
    assert.match(ctx.renderPoll(poll()).querySelector('.meta').textContent, /^(2d|1d \d+h) left$/);
});

test('a poll that has closed since it was fetched is filed under Closed', async () => {
    const { doc, ctx } = setup();
    // What the live listing returns to a page whose tab has been open since
    // yesterday: the API called it open when it answered, and it is not now.
    ctx._fetch = listing(
        [poll({ id: 1, closesAt: new Date(Date.now() - 3600000).toISOString() }), poll({ id: 2 })],
        []
    );

    await ctx.load();

    const open = doc.getElementById('open-polls');
    const past = doc.getElementById('past-polls');

    assert.equal(open.querySelectorAll('.poll').length, 1, 'only the one still running');
    assert.equal(open.querySelector('.poll').dataset.poll, '2');
    assert.equal(past.querySelectorAll('.poll').length, 1, 'the finished one moved across');
    assert.equal(past.querySelector('.poll').dataset.poll, '1');

    assert.equal(doc.getElementById('open-tally').textContent, '1 poll');
    assert.equal(doc.getElementById('past-tally').textContent, '1 poll');
});

test('a poll running out under the reader closes itself and re-asks the API', async () => {
    const { doc, ctx } = setup();
    const running = poll({ id: 1, closesAt: new Date(Date.now() + 20000).toISOString() });

    let asked = 0;
    ctx._fetch = async url => {
        asked++;
        return {
            ok: true,
            json: async () => ({ polls: String(url).includes('past') ? [] : [running], you: 'Joe' }),
        };
    };

    await ctx.load();
    assert.ok(doc.getElementById('open-polls').querySelector('.btn-vote'), 'open, with a ballot');

    // Twenty seconds later, without anything having been fetched since.
    running.closesAt = new Date(Date.now() - 1000).toISOString();
    asked = 0;
    ctx._tick();

    assert.equal(doc.getElementById('open-polls').querySelectorAll('.poll').length, 0);
    assert.equal(doc.getElementById('past-polls').querySelectorAll('.poll').length, 1,
        'the ballot goes at once, without waiting on the network');
    assert.equal(asked, 2, 'and the final tallies are asked for, both halves');
});

/// The list is a snapshot of the moment it was fetched. A page somebody left
/// open has to go and ask again, or a poll opened since simply never arrives
/// and the reader has no way to know they are looking at an old answer.
test('a poll opened after the page loaded arrives without a manual reload', async () => {
    const { doc, ctx } = setup();

    let offered = [poll({ id: 1 })];
    let asked = 0;
    ctx._fetch = async url => {
        asked++;
        return {
            ok: true,
            json: async () => ({ polls: String(url).includes('past') ? [] : offered, you: 'Joe' }),
        };
    };

    await ctx.load();
    assert.equal(doc.getElementById('open-polls').querySelectorAll('.poll').length, 1);

    // An admin opens a second poll. Nothing about this page changed.
    offered = [poll({ id: 1 }), poll({ id: 2, title: 'Opened while you were reading' })];

    asked = 0;
    for (let i = 0; i < 4; i++) ctx._tick();
    await settled();

    assert.equal(asked, 2, 'the page asks again on its own');
    assert.equal(doc.getElementById('open-polls').querySelectorAll('.poll').length, 2,
        'and the new poll is there without anyone pressing reload');
});

/// A refresh redraws every card, which would take a ticked-but-unsent option
/// with it. Two minutes of staleness is the cheaper loss.
test('a refresh is held back while somebody is part-way through voting', async () => {
    const { doc, ctx } = setup();
    let asked = 0;
    ctx._fetch = async url => {
        asked++;
        return {
            ok: true,
            json: async () => ({ polls: String(url).includes('past') ? [] : [poll({ id: 1 })], you: 'Joe' }),
        };
    };

    await ctx.load();

    const input = doc.getElementById('open-polls').querySelectorAll('.choice input')[0];
    input.checked = true;
    input.dispatch('change');

    asked = 0;
    for (let i = 0; i < 4; i++) ctx._tick();

    assert.equal(asked, 0, 'their answer survives the refresh that was due');
    assert.ok(doc.getElementById('open-polls').querySelectorAll('.choice input')[0].checked);
});

test('a countdown that fails to refresh leaves the page it drew alone', async () => {
    const { doc, ctx } = setup();
    const running = poll({ id: 1, closesAt: new Date(Date.now() + 20000).toISOString() });
    ctx._fetch = listing([running], []);

    await ctx.load();

    running.closesAt = new Date(Date.now() - 1000).toISOString();
    ctx._fetch = async () => { throw new Error('offline'); };
    ctx._tick();
    await settled();

    assert.equal(doc.getElementById('past-polls').querySelectorAll('.poll').length, 1,
        'a background refresh that fails must not wipe the poll off the page');
    assert.equal(doc.getElementById('open-polls').querySelectorAll('.empty').length, 1);
    assert.doesNotMatch(doc.getElementById('open-polls').textContent, /Could not load/);
});

// ---------------------------------------------------------------------------
// What each state offers
// ---------------------------------------------------------------------------

test('an unanswered poll offers choices, not results', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll());

    assert.equal(card.querySelectorAll('.choice').length, 2, 'both options are selectable');
    assert.equal(card.querySelectorAll('.result').length, 0, 'no results before you answer');
    assert.ok(card.querySelector('.btn-vote'), 'and a way to answer');
});

/// Showing the running total first anchors people to whatever is winning, so
/// the page withholds it — and says why, rather than leaving a gap.
test('results are withheld until you answer, and the absence is explained', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll());

    const hint = card.querySelectorAll('.thin').map(n => n.textContent).join(' ');
    assert.match(hint, /Results appear once you have voted/);

    const shown = card.textContent;
    assert.ok(!shown.includes('36.9'), 'no percentage may leak before voting');
    assert.ok(!shown.includes('63.1'), 'no percentage may leak before voting');
});

test('the vote button stays disabled until something is picked', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll());
    const button = card.querySelector('.btn-vote');

    assert.ok(button.disabled, 'nothing is selected yet');

    const input = card.querySelectorAll('.choice input')[0];
    input.checked = true;
    input.dispatch('change');

    assert.ok(!button.disabled, 'picking an option enables it');
});

test('a multi-answer poll uses checkboxes and says so on the button', () => {
    const { ctx } = setup();

    const single = ctx.renderPoll(poll());
    assert.equal(single.querySelectorAll('.choice input')[0].type, 'radio');
    assert.equal(single.querySelector('.btn-vote').textContent, 'Vote');

    const multi = ctx.renderPoll(poll({ allowMultiple: true }));
    assert.equal(multi.querySelectorAll('.choice input')[0].type, 'checkbox');
    assert.equal(multi.querySelector('.btn-vote').textContent, 'Submit answers');
    assert.match(multi.querySelector('.foot-note').textContent, /percentages are of voters/);
});

test('an answered poll shows results, your pick, and a way to change it', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({ selected: [11] }));

    assert.equal(card.querySelectorAll('.result').length, 2);
    assert.equal(card.querySelectorAll('.choice').length, 0, 'the ballot is put away');

    const yours = card.querySelectorAll('.yours');
    assert.equal(yours.length, 1, 'exactly one option is marked as yours');
    assert.match(card.querySelectorAll('.result')[0].textContent, /Heavy modpack/);

    assert.ok(!card.querySelector('.btn-vote'), 'no second vote to cast');
    assert.match(card.querySelector('.btn-quiet').textContent, /Change my vote/);

    // The bars have to reach the figure beside them, or the picture and the
    // number disagree about the same result.
    const widths = card.querySelectorAll('.fill').map(f => f.style.getPropertyValue('--w'));
    assert.deepEqual(widths, ['36.9%', '63.1%']);
});

test('changing your vote returns the ballot', () => {
    const { doc, ctx } = setup();
    const answered = poll({ selected: [11] });

    const card = ctx.renderPoll(answered);
    doc.body.appendChild(card);
    card.querySelector('.btn-quiet').dispatch('click');

    const fresh = doc.body.querySelectorAll('.poll')[0];
    assert.equal(fresh.querySelectorAll('.choice').length, 2, 'the options come back');
    assert.deepEqual(answered.selected, [], 'and the old answer is cleared');
});

test('the leading option is marked, and nothing leads an empty poll', () => {
    const { ctx } = setup();

    const rows = ctx.renderPoll(poll({ selected: [11] })).querySelectorAll('.result');
    assert.ok(!rows[0].classList.contains('leading'), '31 votes does not beat 53');
    assert.ok(rows[1].classList.contains('leading'));

    const empty = ctx.renderPoll(poll({
        live: false,
        options: [
            { id: 11, label: 'A', votes: 0, percent: 0 },
            { id: 12, label: 'B', votes: 0, percent: 0 },
        ],
    }));
    for (const row of empty.querySelectorAll('.result')) {
        assert.ok(!row.classList.contains('leading'), 'a poll nobody answered has no winner');
    }
});

test('a closed poll shows its results and offers no controls', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({ live: false, canVote: false, selected: [12] }));

    assert.equal(card.dataset.state, 'closed');
    assert.equal(card.querySelectorAll('.result').length, 2, 'the result is the point');
    assert.ok(!card.querySelector('.btn-vote'));
    assert.ok(!card.querySelector('.btn-quiet'));
    assert.match(card.querySelector('.state').textContent, /Closed/);
});

test('a poll ended early says so rather than looking expired', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({
        live: false,
        canVote: false,
        endedEarly: true,
        endedAt: new Date(Date.now() - 3 * DAY).toISOString(),
    }));

    assert.match(card.querySelector('.state').textContent, /Ended early/);
});

test('a poll you may not answer explains itself instead of showing a ballot', () => {
    const { ctx } = setup();
    const card = ctx.renderPoll(poll({ canVote: false, audienceLabels: ['OGs'] }));

    assert.equal(card.dataset.state, 'locked');
    assert.equal(card.querySelectorAll('.choice').length, 0);
    assert.equal(card.querySelectorAll('.result').length, 0, 'and no peeking at results');
    assert.match(card.querySelector('.locked-note').textContent, /OGs only/);
});

/// Titles and option labels are written by people; the page builds every node
/// with textContent, and this is what stops that from being undone.
test('a title containing markup is text, not markup', () => {
    const { ctx } = setup();
    const nasty = '<img src=x onerror=alert(1)>';
    const card = ctx.renderPoll(poll({ title: nasty, description: nasty }));

    assert.equal(card.querySelector('.poll-title').textContent, nasty);
    assert.equal(card.querySelector('.poll-title').innerHTML, '');
    assert.equal(card.querySelector('.poll-desc').innerHTML, '');
});

// ---------------------------------------------------------------------------
// Casting a vote
// ---------------------------------------------------------------------------

test('voting posts the chosen ids and renders what the server returns', async () => {
    const { doc, ctx } = setup();
    let sent = null;

    const answered = poll({ selected: [11], voters: 85, options: [
        { id: 11, label: 'Heavy modpack', votes: 32, percent: 37.6 },
        { id: 12, label: 'Close to vanilla', votes: 53, percent: 62.4 },
    ] });

    ctx._fetch = async (url, init) => {
        sent = { url, body: JSON.parse(init.body), method: init.method };
        return { ok: true, json: async () => answered };
    };

    const subject = poll();
    const card = ctx.renderPoll(subject);
    doc.body.appendChild(card);

    const input = card.querySelectorAll('.choice input')[0];
    input.checked = true;
    input.dispatch('change');
    await ctx.castVote(subject, card);

    assert.equal(sent.method, 'POST');
    assert.equal(sent.url, '/api/polls/1/vote');
    assert.deepEqual(sent.body, { optionIds: [11] }, 'the ballot, as the API expects it');

    const fresh = doc.body.querySelectorAll('.poll')[0];
    assert.equal(fresh.querySelectorAll('.result').length, 2, 'results replace the ballot');
    assert.match(fresh.querySelector('.foot-note').textContent, /85 votes/,
        'and the count comes from the server, not from adding one locally');
});

test('a multi-answer vote sends every ticked option', async () => {
    const { doc, ctx } = setup();
    let sent = null;
    ctx._fetch = async (url, init) => {
        sent = JSON.parse(init.body);
        return { ok: true, json: async () => poll({ allowMultiple: true, selected: [11, 12] }) };
    };

    const subject = poll({ allowMultiple: true });
    const card = ctx.renderPoll(subject);
    doc.body.appendChild(card);

    for (const input of card.querySelectorAll('.choice input')) {
        input.checked = true;
        input.dispatch('change');
    }
    await ctx.castVote(subject, card);

    assert.deepEqual(sent, { optionIds: [11, 12] });
});

test('a refused vote says why and leaves the ballot usable', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = async () => ({
        ok: false,
        status: 409,
        json: async () => ({ error: 'This poll has closed' }),
    });

    const subject = poll();
    const card = ctx.renderPoll(subject);
    doc.body.appendChild(card);

    const input = card.querySelectorAll('.choice input')[0];
    input.checked = true;
    input.dispatch('change');
    await ctx.castVote(subject, card);

    assert.match(doc.getElementById('toast-text').textContent, /This poll has closed/,
        'the server said why; the page must repeat it');

    const button = card.querySelector('.btn-vote');
    assert.ok(!button.disabled, 'the button must not stay stuck on "Sending"');
    assert.equal(button.textContent, 'Vote');
    assert.equal(card.querySelectorAll('.result').length, 0, 'and no results are invented');
});

test('a vote with nothing selected is not sent', async () => {
    const { doc, ctx } = setup();
    let called = false;
    ctx._fetch = async () => { called = true; return { ok: true, json: async () => poll() }; };

    const subject = poll();
    const card = ctx.renderPoll(subject);
    doc.body.appendChild(card);

    await ctx.castVote(subject, card);
    assert.ok(!called, 'an empty ballot never reaches the server');
});

// ---------------------------------------------------------------------------
// Loading the page
// ---------------------------------------------------------------------------

test('the two halves land in their own sections', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = listing(
        [poll({ id: 1 }), poll({ id: 2 })],
        [poll({ id: 3, live: false })]
    );

    await ctx.load();

    assert.equal(doc.getElementById('open-polls').querySelectorAll('.poll').length, 2);
    assert.equal(doc.getElementById('past-polls').querySelectorAll('.poll').length, 1);
    assert.equal(doc.getElementById('open-tally').textContent, '2 polls');
    assert.equal(doc.getElementById('past-tally').textContent, '1 poll');
});

/// The listings only ever contain polls you are entitled to, so anything still
/// open is answerable — and anything closed is not, however it arrived.
test('open polls arrive votable and closed ones do not', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = listing([poll({ id: 1 })], [poll({ id: 3, live: false })]);

    await ctx.load();

    assert.ok(doc.getElementById('open-polls').querySelector('.btn-vote'), 'open: answerable');
    assert.ok(!doc.getElementById('past-polls').querySelector('.btn-vote'), 'closed: not');
    assert.equal(doc.getElementById('past-polls').querySelectorAll('.result').length, 2,
        'closed polls show their result');
});

test('the signed-in name comes from the session, not the markup', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = listing([], [], 'MapiccOnMC');

    assert.ok(doc.getElementById('who').hidden, 'hidden until the session is known');

    await ctx.load();

    assert.equal(doc.getElementById('who-name').textContent, 'MapiccOnMC');
    assert.ok(!doc.getElementById('who').hidden);
});

test('an unnamed session leaves the pill hidden rather than blank', async () => {
    const { doc, ctx } = setup();
    // null, not undefined: undefined would fall through to listing()'s default.
    ctx._fetch = listing([], [], null);

    await ctx.load();
    assert.ok(doc.getElementById('who').hidden, 'no name, no pill');
    assert.equal(doc.getElementById('who-name').textContent, '');
});

test('empty sections say which one is empty', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = listing([], []);

    await ctx.load();

    assert.match(doc.getElementById('open-polls').querySelector('.empty').textContent,
        /Nothing open right now/);
    assert.match(doc.getElementById('past-polls').querySelector('.empty').textContent,
        /No polls have closed yet/);
});

/// The third way a page can be empty, and the one that hid a real fault.
///
/// A member stopped matching any audience -- their `is_member` was read off
/// the wrong row -- and every poll vanished from their list at once. The page
/// called that "Nothing open right now", which is what it says on a quiet
/// week, so it read as normal for as long as nobody compared two accounts. If
/// polls exist and none of them are yours, the page has to say so.
test('an empty section says so when polls exist that this account cannot see', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = async url => ({
        ok: true,
        json: async () => ({
            polls: [],
            you: 'Joe',
            hiddenCount: String(url).includes('past') ? 1 : 3,
        }),
    });

    await ctx.load();

    const open = doc.getElementById('open-polls').querySelector('.empty').textContent;
    assert.match(open, /3 polls open/);
    assert.match(open, /none of them are open to your account/);
    assert.doesNotMatch(open, /Nothing open right now/,
        'three polls they cannot see is not a quiet week');

    // Singular reads as English, not "1 polls".
    const past = doc.getElementById('past-polls').querySelector('.empty').textContent;
    assert.match(past, /1 poll has closed/);
    assert.doesNotMatch(past, /1 polls/);
});

test('a genuinely empty page keeps its plain wording', async () => {
    const { doc, ctx } = setup();
    // hiddenCount 0 -- there is nothing to see, not something withheld.
    ctx._fetch = async () => ({
        ok: true,
        json: async () => ({ polls: [], you: 'Joe', hiddenCount: 0 }),
    });

    await ctx.load();

    assert.match(doc.getElementById('open-polls').querySelector('.empty').textContent,
        /Nothing open right now/);
});

/// "We could not ask" and "there is nothing to show" look identical if a
/// failure is allowed to render as an empty list.
test('a failed load is reported, not shown as an empty page', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = async () => ({ ok: false, status: 500, json: async () => ({}) });

    await ctx.load();

    const message = doc.getElementById('open-polls').querySelector('.empty').textContent;
    assert.match(message, /Could not load polls/);
    assert.doesNotMatch(message, /Nothing open/, 'must not read as "no polls exist"');
});

test('both halves are requested, each by its own status', async () => {
    const { ctx } = setup();
    const asked = [];
    ctx._fetch = async url => {
        asked.push(String(url));
        return { ok: true, json: async () => ({ polls: [], you: 'Joe' }) };
    };

    await ctx.load();

    assert.ok(asked.some(u => u.includes('status=live')), `no live request: ${asked}`);
    assert.ok(asked.some(u => u.includes('status=past')), `no past request: ${asked}`);
});

// ---------------------------------------------------------------------------
// Forms
// ---------------------------------------------------------------------------

/** A form shaped the way /api/polls returns one: a choice, a required single
 *  date, and an optional multi-date question, all capped to December. */
const form = (over = {}) => poll(Object.assign({
    id: 5,
    kind: 'form',
    title: 'Season 9 launch',
    voters: 12,
    options: [],
    responded: false,
    questions: [
        { id: 1, kind: 'choice', prompt: 'Modpack?', required: true, allowMultiple: false,
          answered: 12, dates: [], selected: [], selectedDates: [],
          options: [
              { id: 10, label: 'Heavy', votes: 8, percent: 66.7 },
              { id: 11, label: 'Light', votes: 4, percent: 33.3 },
          ] },
        { id: 2, kind: 'date', prompt: 'Launch day?', required: true, allowMultiple: false,
          minDate: '2026-12-01', maxDate: '2026-12-31', answered: 12, options: [],
          selected: [], selectedDates: [],
          dates: [
              { date: '2026-12-05', votes: 9, percent: 75 },
              { date: '2026-12-12', votes: 3, percent: 25 },
          ] },
        { id: 3, kind: 'date', prompt: 'Days you can make?', required: false, allowMultiple: true,
          minDate: '2026-12-01', maxDate: '2026-12-31', answered: 0, options: [],
          selected: [], selectedDates: [], dates: [] },
    ],
}, over));

const section = (card, id) => card.querySelector(`.form-q[data-q="${id}"]`);

/** Draws a form into the page, as load() would. */
function drawForm(ctx, doc, subject) {
    const card = ctx.renderPoll(subject);
    doc.getElementById('open-polls').appendChild(card);
    return card;
}

function pickOption(card, questionId, index) {
    const input = section(card, questionId).querySelectorAll('.choice input')[index];
    input.checked = true;
    input.dispatch('change');
}

function typeDate(card, questionId, value) {
    const input = section(card, questionId).querySelector('.date-input');
    input.value = value;
    input.dispatch('input');
    return input;
}

function addDate(card, questionId, value) {
    typeDate(card, questionId, value);
    section(card, questionId).querySelector('.btn-add').dispatch('click');
}

test('an unanswered form offers a ballot for every question, and no results', () => {
    const { doc, ctx } = setup();
    const card = drawForm(ctx, doc, form());

    assert.equal(card.dataset.kind, 'form');
    assert.equal(card.querySelectorAll('fieldset.form-q').length, 3);
    assert.equal(card.querySelectorAll('.result').length, 0, 'results wait for an answer');

    const radios = section(card, 1).querySelectorAll('.choice input');
    assert.equal(radios.length, 2);
    assert.equal(radios[0].type, 'radio');
    assert.equal(radios[0].name, 'poll-5-q-1', 'each question is its own radio group');

    const date = section(card, 2).querySelector('.date-input');
    assert.equal(date.type, 'date');
    assert.equal(date.min, '2026-12-01', 'the caps reach the picker');
    assert.equal(date.max, '2026-12-31');
    assert.match(section(card, 2).querySelector('.hint').textContent, /Dec/);

    assert.match(section(card, 3).querySelector('.tag').textContent, /Optional/);
    assert.ok(section(card, 3).querySelector('.btn-add'), 'a multi-date question collects picks');

    assert.ok(card.querySelector('.btn-vote').disabled, 'nothing answered yet');
    assert.equal(card.querySelector('.btn-vote').textContent, 'Submit answers');
});

test('the send button waits for every required question, not the optional one', () => {
    const { doc, ctx } = setup();
    const card = drawForm(ctx, doc, form());
    const button = card.querySelector('.btn-vote');

    pickOption(card, 1, 0);
    assert.ok(button.disabled, 'the launch day is still required');

    typeDate(card, 2, '2027-01-04');
    assert.ok(button.disabled, 'a date past the cap is not an answer');

    typeDate(card, 2, '2026-12-05');
    assert.ok(!button.disabled, 'the optional question can be left');
});

test('multi-date picks stay inside the window, fold repeats and sort', () => {
    const { doc, ctx } = setup();
    const card = drawForm(ctx, doc, form());

    addDate(card, 3, '2026-12-20');
    addDate(card, 3, '2026-12-06');
    addDate(card, 3, '2026-12-20');
    assert.equal(section(card, 3).querySelectorAll('.date-chip').length, 2, 'the repeat folded');

    addDate(card, 3, '2027-02-01');
    assert.equal(section(card, 3).querySelectorAll('.date-chip').length, 2, 'past the cap is refused');
    assert.match(doc.getElementById('toast-text').textContent, /Pick a day from/);

    const answers = ctx.formAnswers(form(), card, new Map([[3, ['2026-12-06', '2026-12-20']]]));
    assert.deepEqual(answers[2].dates, ['2026-12-06', '2026-12-20']);

    section(card, 3).querySelectorAll('.date-chip button')[0].dispatch('click');
    assert.equal(section(card, 3).querySelectorAll('.date-chip').length, 1, 'a chip can be removed');
});

test('submitting sends one answer per answered question and draws what comes back', async () => {
    const { doc, ctx } = setup();
    let sent = null;

    const back = form({
        responded: true,
        voters: 13,
        questions: form().questions.map(q => Object.assign({}, q, {
            selected: q.id === 1 ? [11] : [],
            selectedDates: q.id === 2 ? ['2026-12-05'] : q.id === 3 ? ['2026-12-06', '2026-12-20'] : [],
        })),
    });
    ctx._fetch = async (url, init) => {
        sent = { url, body: JSON.parse(init.body) };
        return { ok: true, json: async () => back };
    };

    const subject = form();
    const card = drawForm(ctx, doc, subject);
    pickOption(card, 1, 1);
    typeDate(card, 2, '2026-12-05');
    addDate(card, 3, '2026-12-20');
    addDate(card, 3, '2026-12-06');

    card.querySelector('.btn-vote').dispatch('click');
    await settled();

    assert.equal(sent.url, '/api/polls/5/vote');
    assert.deepEqual(sent.body, { answers: [
        { questionId: 1, optionIds: [11] },
        { questionId: 2, dates: ['2026-12-05'] },
        { questionId: 3, dates: ['2026-12-06', '2026-12-20'] },
    ] });

    const fresh = doc.getElementById('open-polls').querySelector('.poll');
    assert.equal(fresh.querySelectorAll('fieldset.form-q').length, 0, 'the ballot is replaced');
    assert.equal(fresh.querySelectorAll('section.form-q').length, 3, 'by every question\'s results');
    assert.match(fresh.querySelector('.foot-note').textContent, /13 responses/);
    assert.match(doc.getElementById('toast-text').textContent, /Answers saved/);
});

test('an optional question left blank is not sent at all', async () => {
    const { doc, ctx } = setup();
    let sent = null;
    ctx._fetch = async (url, init) => {
        sent = JSON.parse(init.body);
        return { ok: true, json: async () => form({ responded: true }) };
    };

    const subject = form();
    const card = drawForm(ctx, doc, subject);
    pickOption(card, 1, 0);
    typeDate(card, 2, '2026-12-12');
    await ctx.castForm(subject, card, new Map([[3, []]]));

    assert.deepEqual(sent.answers.map(a => a.questionId), [1, 2]);
});

test('an answered form shows your picks and can be reopened with them filled in', () => {
    const { doc, ctx } = setup();
    const answered = form({
        responded: true,
        questions: form().questions.map(q => Object.assign({}, q, {
            selected: q.id === 1 ? [10] : [],
            selectedDates: q.id === 2 ? ['2026-12-05'] : q.id === 3 ? ['2026-12-12'] : [],
        })),
    });
    const card = drawForm(ctx, doc, answered);

    const launch = section(card, 2).querySelectorAll('.result');
    assert.equal(launch.length, 2, 'one bar per date somebody picked');
    assert.ok(launch[0].classList.contains('leading'));
    assert.ok(launch[0].querySelector('.yours'), 'your date is marked');
    assert.match(launch[0].querySelector('.result-name').textContent, /5/);
    assert.match(section(card, 3).textContent, /No dates picked yet/);
    assert.match(section(card, 3).textContent, /0 answered/);

    card.querySelector('.btn-quiet').dispatch('click');
    const reopened = doc.getElementById('open-polls').querySelector('.poll');

    assert.equal(reopened.querySelectorAll('fieldset.form-q').length, 3, 'the ballot is back');
    assert.ok(section(reopened, 1).querySelectorAll('.choice input')[0].checked, 'with your option');
    assert.equal(section(reopened, 2).querySelector('.date-input').value, '2026-12-05', 'your date');
    assert.equal(section(reopened, 3).querySelectorAll('.date-chip').length, 1, 'and your picks');
    assert.equal(reopened.querySelector('.btn-vote').textContent, 'Save answers');
    assert.ok(!reopened.querySelector('.btn-vote').disabled, 'already complete, so sendable');
});

test('a closed form shows its results and offers no controls', () => {
    const { doc, ctx } = setup();
    const card = drawForm(ctx, doc, form({ live: false, canVote: false }));

    assert.equal(card.dataset.state, 'closed');
    assert.equal(card.querySelectorAll('section.form-q').length, 3);
    assert.ok(!card.querySelector('.btn-vote'));
    assert.ok(!card.querySelector('.btn-quiet'));
});

test('a refused form says why and leaves the ballot as it was', async () => {
    const { doc, ctx } = setup();
    ctx._fetch = async () => ({
        ok: false,
        status: 400,
        json: async () => ({ error: '"Launch day?": pick a date from 2026-12-01 to 2026-12-31' }),
    });

    const subject = form();
    const card = drawForm(ctx, doc, subject);
    pickOption(card, 1, 0);
    typeDate(card, 2, '2026-12-05');
    card.querySelector('.btn-vote').dispatch('click');
    await settled();

    assert.match(doc.getElementById('toast-text').textContent, /Launch day/);
    assert.ok(!card.querySelector('.btn-vote').disabled);
    assert.equal(card.querySelector('.btn-vote').textContent, 'Submit answers');
    assert.equal(section(card, 2).querySelector('.date-input').value, '2026-12-05', 'nothing was lost');
});

/// Dates are typed into inputs, not ticked, so the check that holds refreshes
/// for a ticked option would not see them.
test('a refresh is held back while somebody is part-way through a form', async () => {
    const { doc, ctx } = setup();
    let asked = 0;
    ctx._fetch = async url => {
        asked++;
        return {
            ok: true,
            json: async () => ({ polls: String(url).includes('past') ? [] : [form()], you: 'Joe' }),
        };
    };

    await ctx.load();
    const card = doc.getElementById('open-polls').querySelector('.poll');
    typeDate(card, 2, '2026-12-05');

    asked = 0;
    for (let i = 0; i < 4; i++) ctx._tick();

    assert.equal(asked, 0, 'their date survives the refresh that was due');
    assert.equal(section(doc.getElementById('open-polls').querySelector('.poll'), 2)
        .querySelector('.date-input').value, '2026-12-05');
});

test('a form date reads as the same day in every time zone', () => {
    const before = process.env.TZ;
    try {
        for (const zone of ['America/Los_Angeles', 'Pacific/Kiritimati', 'UTC']) {
            process.env.TZ = zone;
            const { ctx } = setup();
            assert.match(ctx.day('2026-12-05'), /\b5\b/, `in ${zone}`);
            assert.doesNotMatch(ctx.day('2026-12-05'), /\b4\b|\b6\b/, `in ${zone}`);
        }
    } finally {
        if (before === undefined) delete process.env.TZ; else process.env.TZ = before;
    }
});

test('a form question containing markup is text, not markup', () => {
    const { doc, ctx } = setup();
    const nasty = '<img src=x onerror=alert(1)>';
    const f = form();
    f.questions[0].prompt = nasty;
    const card = drawForm(ctx, doc, f);

    assert.equal(section(card, 1).querySelector('.form-q-title').textContent, nasty);
    assert.equal(section(card, 1).querySelector('.form-q-title').innerHTML, '');
});
