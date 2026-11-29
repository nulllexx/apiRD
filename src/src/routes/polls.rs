//! Polls: an admin asks a question, eligible accounts answer it anonymously.
//!
//! Two surfaces, deliberately separated into two scopes so the management
//! verbs never share a path shape with `/{id}` and no route-ordering trap can
//! develop:
//!
//!   * `/api/admin/polls` — create, browse live and past, end early, extend,
//!     shorten, delete. Gated by `Require<perm::PollsManage>`, which re-checks
//!     the database rather than trusting a token whose expiry is never validated.
//!   * `/api/polls` — what the player-facing frontend calls: which polls I may
//!     answer, what one says, whether I may vote on it, and casting a vote.
//!
//! **Two kinds.** A *poll* asks one question, its options on the poll itself.
//! A *form* asks several, each either a choice (options, like a poll) or a
//! date picked inside a window the admin set. Audiences, exclusions, closing
//! times, ending, extending, shortening and deleting all key on `polls.id` and treat both
//! kinds alike; only creating, voting and the response shape differ.
//!
//! **On anonymity.** A vote is a row in `poll_votes` carrying the voter's id,
//! because a vote that can be changed has to be findable to be replaced. That
//! id is read in exactly two places: to tell you what *you* picked, and to
//! replace your own ballot. No response body ever contains it, for any caller,
//! admin included — `poll_response` is the single place a poll turns into
//! JSON, so that guarantee holds in one readable spot rather than across nine
//! handlers. What this does not defend against is someone reading the database
//! directly; hiding it there too would mean storing bare counters, which would
//! make a cast vote final.

use actix_web::{web, HttpRequest, HttpResponse};
use chrono::{NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::error::AppError;
use crate::access::perm;
use crate::middleware::permission::Require;
use crate::middleware::auth::AuthUser;
use crate::polls::{
    self, Audience, DateCap, Duration, Flags, Kind, QuestionKind, MAX_DATE_PICKS, MAX_OPTIONS,
    MAX_QUESTIONS, MIN_OPTIONS, MIN_QUESTIONS,
};
use crate::routes::console::require_panel_header;
use crate::AppState;

/// Polls per page, in both the live and past lists.
const PAGE_SIZE: i64 = 10;

/// Longest accepted title and option label, matching their `VARCHAR(255)`
/// columns. Checked here so an over-long one is a 400 naming the field rather
/// than a truncation nobody notices or an opaque 500.
const MAX_TITLE: usize = 255;
const MAX_LABEL: usize = 255;

/// Longest accepted description. The column is `TEXT` and would take far more;
/// this is about the poll card staying readable.
const MAX_DESCRIPTION: usize = 4000;

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn now() -> NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

fn rfc3339(at: NaiveDateTime) -> String {
    at.and_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `?,?,?` for an `IN` list of `n` values.
///
/// The string is built from a *count*, never from anything a caller sent — the
/// values themselves are always bound. Concatenating user input into SQL is the
/// one thing none of this may do.
fn placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

// ---------------------------------------------------------------------------
// Response shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct OptionOut {
    id: i64,
    label: String,
    votes: i64,
    percent: f64,
    /// Whether this option is currently ahead. Never set while every option is
    /// on zero — a five-way tie at nothing has no leader, and marking the first
    /// one would invent a result out of an empty poll.
    leading: bool,
}

/// How many people picked one date on a date question.
#[derive(Debug, Serialize)]
struct DateOut {
    /// `YYYY-MM-DD`, with no time zone: the same day for every reader.
    date: String,
    votes: i64,
    percent: f64,
    /// Same rule as [`OptionOut::leading`].
    leading: bool,
}

/// One question on a form, with its results.
#[derive(Debug, Serialize)]
struct QuestionOut {
    id: i64,
    kind: String,
    prompt: String,
    required: bool,
    #[serde(rename = "allowMultiple")]
    allow_multiple: bool,
    /// The date window, on a date question only.
    #[serde(rename = "minDate")]
    min_date: Option<String>,
    #[serde(rename = "maxDate")]
    max_date: Option<String>,
    /// Distinct accounts that answered *this* question -- the denominator for
    /// its percentages. Not the form's respondent count: an optional question
    /// some people skipped would otherwise read as unpopular rather than
    /// unanswered.
    answered: i64,
    /// A choice question's options, in the order written. Empty on a date one.
    options: Vec<OptionOut>,
    /// A date question's tallies: every date somebody picked, earliest first.
    /// Dates nobody picked are left out rather than listed at zero, since a
    /// year-long window would otherwise be 366 empty bars.
    dates: Vec<DateOut>,
    /// The calling user's own answer, as on [`PollOut::selected`].
    selected: Vec<i64>,
    #[serde(rename = "selectedDates")]
    selected_dates: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PollOut {
    id: i64,
    /// `poll` or `form`.
    kind: String,
    title: String,
    description: Option<String>,
    duration: String,
    #[serde(rename = "durationLabel")]
    duration_label: String,
    #[serde(rename = "allowMultiple")]
    allow_multiple: bool,
    #[serde(rename = "createdAt")]
    created_at: String,
    #[serde(rename = "createdBy")]
    created_by: String,
    #[serde(rename = "closesAt")]
    closes_at: Option<String>,
    #[serde(rename = "endedAt")]
    ended_at: Option<String>,
    /// Whether this poll is still taking votes.
    live: bool,
    /// True when a person ended it before its time was up.
    #[serde(rename = "endedEarly")]
    ended_early: bool,
    extended: bool,
    /// True when its closing time was brought forward from the one it opened with.
    shortened: bool,
    audiences: Vec<String>,
    #[serde(rename = "audienceLabels")]
    audience_labels: Vec<String>,
    #[serde(rename = "excludedCount")]
    excluded_count: i64,
    /// Distinct accounts that have answered — the denominator behind every
    /// percentage on this poll.
    voters: i64,
    #[serde(rename = "totalVotes")]
    total_votes: i64,
    /// A poll's options. Empty on a form, whose options live on its questions.
    options: Vec<OptionOut>,
    /// A form's questions. Empty on a poll.
    questions: Vec<QuestionOut>,
    /// The *calling* user's own current answer. Empty for admin listings,
    /// which have no single viewer whose ballot it would be. On a form, every
    /// option they picked across all questions; each question has its own.
    selected: Vec<i64>,
    /// Whether the calling user has answered at all. The way to ask this of a
    /// form, where `selected` stays empty for someone who answered only date
    /// questions.
    responded: bool,
}

// ---------------------------------------------------------------------------
// Loading polls
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct PollRow {
    id: i64,
    title: String,
    description: Option<String>,
    duration: String,
    allow_multiple: bool,
    kind: String,
    created_at: NaiveDateTime,
    created_by: String,
    closes_at: Option<NaiveDateTime>,
    ended_at: Option<NaiveDateTime>,
}

impl PollRow {
    fn is_form(&self) -> bool {
        Kind::parse(&self.kind) == Some(Kind::Form)
    }
}

/// Binds each id in turn, for a query whose `IN (...)` was built by
/// [`placeholders`]. Called once per `IN` list, so a query naming the batch
/// twice binds it twice.
fn bind_ids<'q, O>(
    mut q: sqlx::query::QueryAs<'q, sqlx::MySql, O, sqlx::mysql::MySqlArguments>,
    ids: &'q [i64],
) -> sqlx::query::QueryAs<'q, sqlx::MySql, O, sqlx::mysql::MySqlArguments> {
    for id in ids {
        q = q.bind(id);
    }
    q
}

/// Marks the leaders among some tallies: whichever have the most votes,
/// provided that is more than none.
fn mark_leaders(votes: &[i64]) -> Vec<bool> {
    let best = votes.iter().copied().max().unwrap_or(0);
    votes.iter().map(|v| best > 0 && *v == best).collect()
}

/// Turns poll rows into their JSON shape, gathering options, tallies,
/// audiences and exclusion counts for the whole batch at once.
///
/// Six queries regardless of how many polls are on the page — a per-poll loop
/// here would be eleven round trips for a full page of ten and would grow with
/// it. A page holding a form adds four more, again for the whole batch.
///
/// `viewer` is the calling user's id when there is one, used only to fill in
/// their own `selected` answers.
async fn poll_response(
    pool: &sqlx::MySqlPool,
    rows: Vec<PollRow>,
    viewer: Option<&str>,
) -> Result<Vec<PollOut>, AppError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let marks = placeholders(ids.len());

    // Options, in the order the admin wrote them. `question_id` is NULL on a
    // poll's own options and names the question on a form's.
    let sql = format!(
        "SELECT poll_id, id, question_id, label FROM poll_options
         WHERE poll_id IN ({marks}) ORDER BY poll_id, position, id"
    );
    let option_rows =
        bind_ids(sqlx::query_as::<_, (i64, i64, Option<i64>, String)>(&sql), &ids)
            .fetch_all(pool)
            .await?;

    // Per-option tallies. Option ids are unique across every poll, so this one
    // query serves a form's choice questions too.
    let sql = format!(
        "SELECT poll_id, option_id, COUNT(*) FROM poll_votes
         WHERE poll_id IN ({marks}) GROUP BY poll_id, option_id"
    );
    let tallies: HashMap<(i64, i64), i64> =
        bind_ids(sqlx::query_as::<_, (i64, i64, i64)>(&sql), &ids)
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|(poll, option, n)| ((poll, option), n))
            .collect();

    // Distinct voters, which is the denominator for every percentage on a
    // poll. Counted across both answer tables, because someone who answered
    // only a form's date questions has still responded.
    let sql = format!(
        "SELECT poll_id, COUNT(DISTINCT user_id) FROM (
             SELECT poll_id, user_id FROM poll_votes WHERE poll_id IN ({marks})
             UNION ALL
             SELECT poll_id, user_id FROM poll_date_answers WHERE poll_id IN ({marks})
         ) answers GROUP BY poll_id"
    );
    let q = bind_ids(sqlx::query_as::<_, (i64, i64)>(&sql), &ids);
    let voters: HashMap<i64, i64> = bind_ids(q, &ids).fetch_all(pool).await?.into_iter().collect();

    // Audiences.
    let sql =
        format!("SELECT poll_id, audience FROM poll_audience WHERE poll_id IN ({marks})");
    let mut audiences: HashMap<i64, Vec<String>> = HashMap::new();
    for (poll, audience) in bind_ids(sqlx::query_as::<_, (i64, String)>(&sql), &ids)
        .fetch_all(pool)
        .await?
    {
        audiences.entry(poll).or_default().push(audience);
    }

    // How many people were excluded by hand. The count only -- who they are is
    // the admin's business, and naming them in a poll body would put a list of
    // people the admin distrusts in front of anyone who can read a poll.
    let sql = format!(
        "SELECT poll_id, COUNT(*) FROM poll_exclusions
         WHERE poll_id IN ({marks}) GROUP BY poll_id"
    );
    let excluded: HashMap<i64, i64> = bind_ids(sqlx::query_as::<_, (i64, i64)>(&sql), &ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();

    // The viewer's own answers.
    let mut selected: HashMap<i64, Vec<i64>> = HashMap::new();
    if let Some(user_id) = viewer {
        let sql = format!(
            "SELECT poll_id, option_id FROM poll_votes
             WHERE poll_id IN ({marks}) AND user_id = ?"
        );
        let q = bind_ids(sqlx::query_as::<_, (i64, i64)>(&sql), &ids).bind(user_id);
        for (poll, option) in q.fetch_all(pool).await? {
            selected.entry(poll).or_default().push(option);
        }
    }

    let forms = FormData::load(pool, &rows, &ids, &marks, viewer).await?;

    let at = now();
    let mut out = Vec::with_capacity(rows.len());

    for row in rows {
        let voters_here = voters.get(&row.id).copied().unwrap_or(0);
        let is_form = row.is_form();

        // A poll's own options -- those with no question. A form has none.
        let mut options: Vec<OptionOut> = option_rows
            .iter()
            .filter(|(poll, _, question, _)| *poll == row.id && question.is_none())
            .map(|(_, option_id, _, label)| {
                let votes = tallies.get(&(row.id, *option_id)).copied().unwrap_or(0);
                OptionOut {
                    id: *option_id,
                    label: label.clone(),
                    votes,
                    percent: polls::percent(votes, voters_here),
                    leading: false,
                }
            })
            .collect();

        let leaders = mark_leaders(&options.iter().map(|o| o.votes).collect::<Vec<_>>());
        for (option, leading) in options.iter_mut().zip(leaders) {
            option.leading = leading;
        }

        let my_options = selected.remove(&row.id).unwrap_or_default();

        let questions = if is_form {
            forms.questions_for(row.id, &option_rows, &tallies, &my_options)
        } else {
            Vec::new()
        };

        let total_votes = options.iter().map(|o| o.votes).sum::<i64>()
            + questions
                .iter()
                .map(|q| {
                    q.options.iter().map(|o| o.votes).sum::<i64>()
                        + q.dates.iter().map(|d| d.votes).sum::<i64>()
                })
                .sum::<i64>();

        let responded = !my_options.is_empty() || questions.iter().any(|q| !q.selected_dates.is_empty());

        let mut audience_codes = audiences.remove(&row.id).unwrap_or_default();
        audience_codes.sort();
        let audience_labels = audience_codes
            .iter()
            .map(|code| {
                Audience::parse(code)
                    .map(|a| a.label().to_string())
                    .unwrap_or_else(|| code.clone())
            })
            .collect();

        let duration = Duration::parse(&row.duration);
        let extended = was_extended(duration.as_ref(), row.created_at, row.closes_at);
        let shortened = was_shortened(duration.as_ref(), row.created_at, row.closes_at);
        let live = polls::is_live(row.ended_at, row.closes_at, at);

        // "Ended early" means a person stopped it while it still had time. A
        // permanent poll has no natural end, so ending one is always early.
        let ended_early = match (row.ended_at, row.closes_at) {
            (Some(ended), Some(closes)) => ended < closes,
            (Some(_), None) => true,
            _ => false,
        };

        out.push(PollOut {
            id: row.id,
            kind: if is_form { Kind::Form } else { Kind::Poll }.as_str().to_string(),
            title: row.title,
            description: row.description,
            duration_label: duration
                .map(|d| d.label().to_string())
                .unwrap_or_else(|| row.duration.clone()),
            duration: row.duration,
            allow_multiple: row.allow_multiple,
            created_at: rfc3339(row.created_at),
            created_by: row.created_by,
            closes_at: row.closes_at.map(rfc3339),
            ended_at: row.ended_at.map(rfc3339),
            live,
            ended_early,
            extended,
            shortened,
            audiences: audience_codes,
            audience_labels,
            excluded_count: excluded.get(&row.id).copied().unwrap_or(0),
            voters: voters_here,
            total_votes,
            options,
            questions,
            selected: my_options,
            responded,
        });
    }

    Ok(out)
}

/// One stored form question, as `poll_response` and voting both read it.
#[derive(Debug, Clone)]
struct QuestionRow {
    poll_id: i64,
    id: i64,
    kind: Option<QuestionKind>,
    prompt: String,
    required: bool,
    allow_multiple: bool,
    min_date: Option<NaiveDate>,
    max_date: Option<NaiveDate>,
}

impl QuestionRow {
    fn cap(&self) -> Option<DateCap> {
        match (self.min_date, self.max_date) {
            (Some(earliest), Some(latest)) => DateCap::new(earliest, latest).ok(),
            _ => None,
        }
    }
}

/// Loads the questions of every form in `ids`, in the order written.
async fn load_questions(
    pool: &sqlx::MySqlPool,
    ids: &[i64],
    marks: &str,
) -> Result<Vec<QuestionRow>, AppError> {
    let sql = format!(
        "SELECT poll_id, id, kind, prompt, is_required, allow_multiple, min_date, max_date
         FROM poll_questions WHERE poll_id IN ({marks}) ORDER BY poll_id, position, id"
    );
    type Row = (i64, i64, String, String, bool, bool, Option<NaiveDate>, Option<NaiveDate>);
    let rows = bind_ids(sqlx::query_as::<_, Row>(&sql), ids)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .map(
            |(poll_id, id, kind, prompt, required, allow_multiple, min_date, max_date)| QuestionRow {
                poll_id,
                id,
                kind: QuestionKind::parse(&kind),
                prompt,
                required,
                allow_multiple,
                min_date,
                max_date,
            },
        )
        .collect())
}

/// What a page holding forms needs beyond what a poll does: the questions,
/// how many answered each, the date tallies, and the viewer's own dates.
///
/// Empty, and costing no queries at all, when no row on the page is a form.
#[derive(Default)]
struct FormData {
    questions: Vec<QuestionRow>,
    answered: HashMap<i64, i64>,
    date_tallies: HashMap<i64, Vec<(NaiveDate, i64)>>,
    my_dates: HashMap<i64, Vec<NaiveDate>>,
}

impl FormData {
    async fn load(
        pool: &sqlx::MySqlPool,
        rows: &[PollRow],
        ids: &[i64],
        marks: &str,
        viewer: Option<&str>,
    ) -> Result<Self, AppError> {
        if !rows.iter().any(PollRow::is_form) {
            return Ok(Self::default());
        }

        let questions = load_questions(pool, ids, marks).await?;

        // Distinct answerers per question, across both kinds of answer.
        let sql = format!(
            "SELECT question_id, COUNT(DISTINCT user_id) FROM (
                 SELECT o.question_id, v.user_id FROM poll_votes v
                 JOIN poll_options o ON o.id = v.option_id
                 WHERE v.poll_id IN ({marks}) AND o.question_id IS NOT NULL
                 UNION ALL
                 SELECT question_id, user_id FROM poll_date_answers WHERE poll_id IN ({marks})
             ) answers GROUP BY question_id"
        );
        let q = bind_ids(sqlx::query_as::<_, (i64, i64)>(&sql), ids);
        let answered: HashMap<i64, i64> =
            bind_ids(q, ids).fetch_all(pool).await?.into_iter().collect();

        // Date tallies, earliest first so the bars read as a calendar.
        let sql = format!(
            "SELECT question_id, answer_date, COUNT(*) FROM poll_date_answers
             WHERE poll_id IN ({marks})
             GROUP BY question_id, answer_date ORDER BY question_id, answer_date"
        );
        let mut date_tallies: HashMap<i64, Vec<(NaiveDate, i64)>> = HashMap::new();
        for (question, date, n) in bind_ids(sqlx::query_as::<_, (i64, NaiveDate, i64)>(&sql), ids)
            .fetch_all(pool)
            .await?
        {
            date_tallies.entry(question).or_default().push((date, n));
        }

        let mut my_dates: HashMap<i64, Vec<NaiveDate>> = HashMap::new();
        if let Some(user_id) = viewer {
            let sql = format!(
                "SELECT question_id, answer_date FROM poll_date_answers
                 WHERE poll_id IN ({marks}) AND user_id = ? ORDER BY answer_date"
            );
            let q = bind_ids(sqlx::query_as::<_, (i64, NaiveDate)>(&sql), ids).bind(user_id);
            for (question, date) in q.fetch_all(pool).await? {
                my_dates.entry(question).or_default().push(date);
            }
        }

        Ok(Self {
            questions,
            answered,
            date_tallies,
            my_dates,
        })
    }

    /// One form's questions with their results.
    fn questions_for(
        &self,
        poll_id: i64,
        option_rows: &[(i64, i64, Option<i64>, String)],
        tallies: &HashMap<(i64, i64), i64>,
        my_options: &[i64],
    ) -> Vec<QuestionOut> {
        self.questions
            .iter()
            .filter(|q| q.poll_id == poll_id)
            .map(|q| {
                let answered = self.answered.get(&q.id).copied().unwrap_or(0);

                let mut options: Vec<OptionOut> = option_rows
                    .iter()
                    .filter(|(_, _, question, _)| *question == Some(q.id))
                    .map(|(_, option_id, _, label)| {
                        let votes = tallies.get(&(poll_id, *option_id)).copied().unwrap_or(0);
                        OptionOut {
                            id: *option_id,
                            label: label.clone(),
                            votes,
                            percent: polls::percent(votes, answered),
                            leading: false,
                        }
                    })
                    .collect();
                let leaders = mark_leaders(&options.iter().map(|o| o.votes).collect::<Vec<_>>());
                for (option, leading) in options.iter_mut().zip(leaders) {
                    option.leading = leading;
                }

                let picked = self.date_tallies.get(&q.id).cloned().unwrap_or_default();
                let leaders = mark_leaders(&picked.iter().map(|(_, n)| *n).collect::<Vec<_>>());
                let dates = picked
                    .into_iter()
                    .zip(leaders)
                    .map(|((date, votes), leading)| DateOut {
                        date: polls::format_date(date),
                        votes,
                        percent: polls::percent(votes, answered),
                        leading,
                    })
                    .collect();

                let selected = options
                    .iter()
                    .map(|o| o.id)
                    .filter(|id| my_options.contains(id))
                    .collect();

                QuestionOut {
                    id: q.id,
                    kind: q
                        .kind
                        .map(|k| k.as_str().to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    prompt: q.prompt.clone(),
                    required: q.required,
                    allow_multiple: q.allow_multiple,
                    min_date: q.min_date.map(polls::format_date),
                    max_date: q.max_date.map(polls::format_date),
                    answered,
                    options,
                    dates,
                    selected,
                    selected_dates: self
                        .my_dates
                        .get(&q.id)
                        .map(|ds| ds.iter().copied().map(polls::format_date).collect())
                        .unwrap_or_default(),
                }
            })
            .collect()
    }
}

const POLL_COLUMNS: &str = "id, title, description, duration, allow_multiple, kind,
     created_at, created_by, closes_at, ended_at";

async fn load_one(pool: &sqlx::MySqlPool, id: i64) -> Result<PollRow, AppError> {
    sqlx::query_as::<_, PollRow>(&format!("SELECT {POLL_COLUMNS} FROM polls WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

// ---------------------------------------------------------------------------
// Who the caller is
// ---------------------------------------------------------------------------

/// The caller's account id and the flags an eligibility decision needs.
///
/// Read from the database, not from the session token: `is_member` is not a
/// JWT claim at all, and `middleware::auth` disables expiry validation, so the
/// token cannot be trusted about privilege. "Admin" means holding the admin
/// role (see `crate::access`). `routes::auth::access` re-reads for the same
/// reason.
///
/// Matched on `users.id` first and only then on the username. The id is what
/// every other poll table keys on -- `poll_exclusions`, `poll_votes` -- so
/// resolving the caller by name opened a gap between the row the *poll* tables
/// mean and the row the flags are read from. Two accounts that differ only in
/// the case of their username, or a second row created by the Google sign-in
/// path, are enough: the name lands on the wrong row, `is_member` reads back
/// false, and every members-only poll silently vanishes from that person's
/// list. The username fallback is kept for sessions issued before the id claim
/// could be relied on.
///
/// The three flags are read as `Option<bool>` because their columns are
/// `BOOLEAN DEFAULT FALSE` and nullable: a NULL decoded straight into `bool`
/// is a sqlx error, which would turn one odd row into a 500 on a page that
/// should simply have told them they are not a member.
async fn viewer(pool: &sqlx::MySqlPool, auth: &AuthUser) -> Result<(String, Flags), AppError> {
    const FLAGS: &str = "SELECT id, is_member, is_og FROM users";

    let mut row: Option<(String, Option<bool>, Option<bool>)> = None;

    if !auth.id.is_empty() {
        row = sqlx::query_as(&format!("{FLAGS} WHERE id = ?"))
            .bind(&auth.id)
            .fetch_optional(pool)
            .await?;
    }

    if row.is_none() {
        row = sqlx::query_as(&format!("{FLAGS} WHERE username = ?"))
            .bind(&auth.username)
            .fetch_optional(pool)
            .await?;
    }

    let (id, is_member, is_og) =
        row.ok_or_else(|| AppError::Unauthorized("Unknown account".to_string()))?;

    let (_, perms) = crate::access::store::grants_for(pool, &id).await?;

    Ok((
        id,
        Flags {
            is_admin: perms.is_superuser(),
            is_member: is_member.unwrap_or(false),
            is_og: is_og.unwrap_or(false),
        },
    ))
}

/// Why a caller may not vote on a poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// Named on the poll's exclusion list.
    Excluded,
    /// Does not belong to any audience the poll is open to.
    NotEligible,
    /// Eligible, but the poll is no longer taking votes.
    Closed,
}

impl Refusal {
    fn as_str(&self) -> &'static str {
        match self {
            Refusal::Excluded => "excluded",
            Refusal::NotEligible => "not_eligible",
            Refusal::Closed => "closed",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Refusal::Excluded => "You have been excluded from this poll",
            Refusal::NotEligible => "This poll is not open to your account",
            Refusal::Closed => "This poll has closed",
        }
    }
}

/// Whether this account may *see* the poll: in one of its audiences, and not
/// individually excluded. Separate from whether the poll is still open, so a
/// closed poll stays readable to the people it was for.
async fn eligibility(
    pool: &sqlx::MySqlPool,
    poll_id: i64,
    user_id: &str,
    flags: Flags,
) -> Result<Option<Refusal>, AppError> {
    let excluded: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM poll_exclusions WHERE poll_id = ? AND user_id = ?")
            .bind(poll_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;

    if excluded.is_some() {
        return Ok(Some(Refusal::Excluded));
    }

    let rows: Vec<(String,)> = sqlx::query_as("SELECT audience FROM poll_audience WHERE poll_id = ?")
        .bind(poll_id)
        .fetch_all(pool)
        .await?;

    let audiences: Vec<Audience> = rows
        .iter()
        .filter_map(|(code,)| Audience::parse(code))
        .collect();

    if polls::in_audience(&audiences, flags) {
        Ok(None)
    } else {
        Ok(Some(Refusal::NotEligible))
    }
}

/// The audience codes this account satisfies, for filtering a whole list of
/// polls in one query instead of one per poll.
fn audiences_for(flags: Flags) -> Vec<&'static str> {
    let mut out = vec![Audience::Everyone.as_str()];
    if flags.is_admin {
        out.push(Audience::Admins.as_str());
    }
    if flags.is_member {
        out.push(Audience::Members.as_str());
    }
    if flags.is_og {
        out.push(Audience::Ogs.as_str());
    }
    out
}

// ---------------------------------------------------------------------------
// Creating a poll
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct CreatePollBody {
    /// `poll` or `form`. Absent means `poll`, so every client written before
    /// forms existed keeps working unchanged.
    kind: Option<String>,
    title: Option<String>,
    description: Option<String>,
    duration: Option<String>,
    #[serde(rename = "allowMultiple", default)]
    allow_multiple: bool,
    options: Option<Vec<String>>,
    /// A form's questions. Refused on a poll.
    questions: Option<Vec<QuestionBody>>,
    audiences: Option<Vec<String>>,
    #[serde(default)]
    exclusions: Vec<String>,
}

/// One question as the panel sends it.
#[derive(Debug, Default, Deserialize)]
pub struct QuestionBody {
    /// `choice` or `date`.
    kind: Option<String>,
    prompt: Option<String>,
    /// Absent means required: a question is on the form because the admin
    /// wants it answered, and an optional one is the case to ask for.
    required: Option<bool>,
    #[serde(rename = "allowMultiple", default)]
    allow_multiple: bool,
    /// A choice question's options.
    options: Option<Vec<String>>,
    /// A date question's window, both `YYYY-MM-DD` and both required.
    #[serde(rename = "minDate")]
    min_date: Option<String>,
    #[serde(rename = "maxDate")]
    max_date: Option<String>,
}

/// A create request that has been checked over.
#[derive(Debug, PartialEq, Eq)]
struct NewPoll {
    kind: Kind,
    title: String,
    description: Option<String>,
    duration: Duration,
    allow_multiple: bool,
    /// A poll's options. Empty on a form.
    options: Vec<String>,
    /// A form's questions. Empty on a poll.
    questions: Vec<NewQuestion>,
    audiences: Vec<Audience>,
}

/// A form question that has been checked over.
#[derive(Debug, PartialEq, Eq)]
struct NewQuestion {
    kind: QuestionKind,
    prompt: String,
    required: bool,
    allow_multiple: bool,
    /// A choice question's options. Empty on a date question.
    options: Vec<String>,
    /// A date question's window. `None` on a choice question.
    cap: Option<DateCap>,
}

/// Checks a list of option labels, for a poll or for one choice question.
///
/// `what` names the thing that needs them in the count message, so a form's
/// question does not get told that "a poll" needs two options.
fn validate_options(raw: &[String], what: &str) -> Result<Vec<String>, String> {
    let mut options: Vec<String> = Vec::with_capacity(raw.len());
    for option in raw {
        let label = option.trim();
        // Not skipped: a blank row means the admin left one half-filled, and
        // dropping it silently would publish a poll that asks something other
        // than what they were looking at.
        if label.is_empty() {
            return Err("Options cannot be blank".to_string());
        }
        if label.chars().count() > MAX_LABEL {
            return Err(format!("Options must be {MAX_LABEL} characters or fewer"));
        }
        // Two identical options split the same answer across two bars, and
        // nobody can read the result.
        if options
            .iter()
            .any(|seen: &String| seen.to_lowercase() == label.to_lowercase())
        {
            return Err(format!("Duplicate option: {label}"));
        }
        options.push(label.to_string());
    }

    if options.len() < MIN_OPTIONS {
        return Err(format!("{what} needs at least {MIN_OPTIONS} options"));
    }
    if options.len() > MAX_OPTIONS {
        return Err(format!("{what} can have at most {MAX_OPTIONS} options"));
    }
    Ok(options)
}

/// Checks one form question. Errors are bare; the caller says which question.
fn validate_question(body: &QuestionBody) -> Result<NewQuestion, String> {
    let prompt = body.prompt.as_deref().unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        return Err("a question is required".to_string());
    }
    if prompt.chars().count() > MAX_TITLE {
        return Err(format!("questions must be {MAX_TITLE} characters or fewer"));
    }

    let kind = match body.kind.as_deref().map(str::trim) {
        None | Some("") => return Err("choose what sort of answer it takes".to_string()),
        Some(raw) => QuestionKind::parse(raw)
            .ok_or_else(|| format!("kind must be one of: {}", QuestionKind::allowed()))?,
    };

    let raw_options = body.options.as_deref().unwrap_or_default();
    let has_dates = body.min_date.is_some() || body.max_date.is_some();

    let (options, cap) = match kind {
        QuestionKind::Choice => {
            // Refused rather than ignored: a choice question carrying a date
            // window means the panel built something other than what the
            // admin was shown.
            if has_dates {
                return Err("a choice question has no date range".to_string());
            }
            (validate_options(raw_options, "A choice question")?, None)
        }
        QuestionKind::Date => {
            if !raw_options.is_empty() {
                return Err("a date question has no options".to_string());
            }
            let read = |raw: Option<&str>, which: &str| match raw.map(str::trim) {
                None | Some("") => Err(format!("a date question needs its {which} date")),
                Some(text) => polls::parse_date(text)
                    .ok_or_else(|| format!("the {which} date must be written YYYY-MM-DD")),
            };
            let earliest = read(body.min_date.as_deref(), "earliest")?;
            let latest = read(body.max_date.as_deref(), "latest")?;
            (Vec::new(), Some(DateCap::new(earliest, latest)?))
        }
    };

    Ok(NewQuestion {
        kind,
        prompt,
        required: body.required.unwrap_or(true),
        allow_multiple: body.allow_multiple,
        options,
        cap,
    })
}

/// Checks a create request, returning the message to send back on refusal.
///
/// Split out from the handler so every rule below is testable without a
/// database or an HTTP request.
fn validate_new_poll(body: &CreatePollBody) -> Result<NewPoll, String> {
    let kind = match body.kind.as_deref().map(str::trim) {
        None | Some("") => Kind::Poll,
        Some(raw) => {
            Kind::parse(raw).ok_or_else(|| format!("kind must be one of: {}", Kind::allowed()))?
        }
    };

    let title = body.title.as_deref().unwrap_or("").trim().to_string();
    if title.is_empty() {
        return Err("A title is required".to_string());
    }
    if title.chars().count() > MAX_TITLE {
        return Err(format!("Title must be {MAX_TITLE} characters or fewer"));
    }

    let description = match body.description.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => {
            if text.chars().count() > MAX_DESCRIPTION {
                return Err(format!(
                    "Description must be {MAX_DESCRIPTION} characters or fewer"
                ));
            }
            Some(text.to_string())
        }
    };

    let duration = match body.duration.as_deref() {
        None | Some("") => return Err("A duration is required".to_string()),
        Some(raw) => Duration::parse(raw)
            .ok_or_else(|| format!("duration must be one of: {}", Duration::allowed()))?,
    };

    let raw_options = body.options.as_deref().unwrap_or_default();
    let raw_questions = body.questions.as_deref().unwrap_or_default();

    // The two shapes are refused when mixed rather than one half ignored.
    // Either way round, the panel sent something other than what the admin
    // was looking at, and publishing half of it would be a different poll.
    let (options, questions, allow_multiple) = match kind {
        Kind::Poll => {
            if !raw_questions.is_empty() {
                return Err("Only a form has questions; send kind \"form\"".to_string());
            }
            (validate_options(raw_options, "A poll")?, Vec::new(), body.allow_multiple)
        }
        Kind::Form => {
            if !raw_options.is_empty() {
                return Err("A form's options belong to its questions".to_string());
            }
            if body.allow_multiple {
                return Err("On a form, multiple answers are chosen per question".to_string());
            }
            if raw_questions.len() < MIN_QUESTIONS {
                return Err(format!("A form needs at least {MIN_QUESTIONS} question"));
            }
            if raw_questions.len() > MAX_QUESTIONS {
                return Err(format!("A form can have at most {MAX_QUESTIONS} questions"));
            }

            let mut questions: Vec<NewQuestion> = Vec::with_capacity(raw_questions.len());
            for (i, raw) in raw_questions.iter().enumerate() {
                let question =
                    validate_question(raw).map_err(|e| format!("Question {}: {e}", i + 1))?;
                // The same question twice splits one answer across two sets of
                // results, exactly as a duplicate option would.
                if questions
                    .iter()
                    .any(|seen| seen.prompt.to_lowercase() == question.prompt.to_lowercase())
                {
                    return Err(format!("Question {}: asked twice", i + 1));
                }
                questions.push(question);
            }
            (Vec::new(), questions, false)
        }
    };

    let raw_audiences = body.audiences.clone().unwrap_or_default();
    let mut audiences: Vec<Audience> = Vec::new();
    for code in &raw_audiences {
        let audience = Audience::parse(code.trim())
            .ok_or_else(|| format!("audiences must be from: {}", Audience::allowed()))?;
        if !audiences.contains(&audience) {
            audiences.push(audience);
        }
    }
    if audiences.is_empty() {
        return Err("Choose at least one group who can vote".to_string());
    }

    Ok(NewPoll {
        kind,
        title,
        description,
        duration,
        allow_multiple,
        options,
        questions,
        audiences,
    })
}

/// Inserts option labels for a poll, or for one question when `question_id`
/// is given. A no-op for an empty list, which a form's poll row has.
async fn insert_options(
    tx: &mut sqlx::Transaction<'_, sqlx::MySql>,
    poll_id: i64,
    question_id: Option<i64>,
    labels: &[String],
) -> Result<(), AppError> {
    if labels.is_empty() {
        return Ok(());
    }
    let values = (0..labels.len())
        .map(|_| "(?,?,?,?)")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "INSERT INTO poll_options (poll_id, question_id, position, label) VALUES {values}"
    );
    let mut q = sqlx::query(&sql);
    for (position, label) in labels.iter().enumerate() {
        q = q.bind(poll_id).bind(question_id).bind(position as i32).bind(label);
    }
    q.execute(&mut **tx).await?;
    Ok(())
}

/// POST /api/admin/polls — open a poll (admin only)
async fn create_poll(
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    body: web::Json<CreatePollBody>,
) -> Result<HttpResponse, AppError> {
    let new = validate_new_poll(&body).map_err(AppError::BadRequest)?;

    // Resolve the exclusion list to account ids.
    //
    // An unknown name is refused rather than dropped: silently ignoring a
    // typo'd username is how somebody ends up voting who was meant to be kept
    // out, and the admin would have no way to tell.
    let mut wanted: Vec<String> = Vec::new();
    for name in &body.exclusions {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if !wanted.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
            wanted.push(name.to_string());
        }
    }

    let mut exclusion_ids: Vec<String> = Vec::new();
    if !wanted.is_empty() {
        let marks = placeholders(wanted.len());
        let sql = format!("SELECT id, username FROM users WHERE username IN ({marks})");
        let mut q = sqlx::query_as::<_, (String, String)>(&sql);
        for name in &wanted {
            q = q.bind(name);
        }
        let found = q.fetch_all(&state.pool).await?;

        let missing: Vec<&str> = wanted
            .iter()
            .filter(|name| {
                !found
                    .iter()
                    .any(|(_, username)| username.eq_ignore_ascii_case(name))
            })
            .map(|s| s.as_str())
            .collect();

        if !missing.is_empty() {
            return Err(AppError::BadRequest(format!(
                "No such account: {}",
                missing.join(", ")
            )));
        }

        exclusion_ids = found.into_iter().map(|(id, _)| id).collect();
    }

    let created_at = now();
    let closes_at = new.duration.closes_at(created_at);

    // A transaction, because a poll is not one row. If the options insert
    // failed after the poll row landed, the result would be a question with no
    // answers -- visible in the panel, unanswerable, and needing a hand to
    // clean up.
    let mut tx = state.pool.begin().await?;

    let result = sqlx::query(
        "INSERT INTO polls
            (title, description, duration, allow_multiple, kind,
             created_at, created_by, closes_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&new.title)
    .bind(&new.description)
    .bind(new.duration.as_str())
    .bind(new.allow_multiple)
    .bind(new.kind.as_str())
    .bind(created_at)
    .bind(&admin.username)
    .bind(closes_at)
    .execute(&mut *tx)
    .await?;

    let poll_id = result.last_insert_id() as i64;

    insert_options(&mut tx, poll_id, None, &new.options).await?;

    // One insert per question, because each question's options need the id
    // it was given. Ten at most, inside the same transaction as the rest.
    for (position, question) in new.questions.iter().enumerate() {
        let result = sqlx::query(
            "INSERT INTO poll_questions
                (poll_id, position, kind, prompt, is_required, allow_multiple, min_date, max_date)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(poll_id)
        .bind(position as i32)
        .bind(question.kind.as_str())
        .bind(&question.prompt)
        .bind(question.required)
        .bind(question.allow_multiple)
        .bind(question.cap.map(|c| c.earliest()))
        .bind(question.cap.map(|c| c.latest()))
        .execute(&mut *tx)
        .await?;

        let question_id = result.last_insert_id() as i64;
        insert_options(&mut tx, poll_id, Some(question_id), &question.options).await?;
    }

    let values = (0..new.audiences.len())
        .map(|_| "(?,?)")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("INSERT INTO poll_audience (poll_id, audience) VALUES {values}");
    let mut q = sqlx::query(&sql);
    for audience in &new.audiences {
        q = q.bind(poll_id).bind(audience.as_str());
    }
    q.execute(&mut *tx).await?;

    if !exclusion_ids.is_empty() {
        let values = (0..exclusion_ids.len())
            .map(|_| "(?,?)")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("INSERT INTO poll_exclusions (poll_id, user_id) VALUES {values}");
        let mut q = sqlx::query(&sql);
        for user_id in &exclusion_ids {
            q = q.bind(poll_id).bind(user_id);
        }
        q.execute(&mut *tx).await?;
    }

    tx.commit().await?;

    log::info!(
        "{} {} opened by {} ({} options, {} questions, {} excluded)",
        new.kind.as_str(),
        poll_id,
        admin.username,
        new.options.len(),
        new.questions.len(),
        exclusion_ids.len()
    );

    let row = load_one(&state.pool, poll_id).await?;
    let out = poll_response(&state.pool, vec![row], None).await?;

    Ok(HttpResponse::Created().json(serde_json::json!({
        "id": poll_id,
        "poll": out.into_iter().next(),
    })))
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    status: Option<String>,
    page: Option<i64>,
}

/// Reads the `status` filter shared by both listings.
///
/// `true` for the live half, `false` for the past half. Absent means live,
/// which is the answer to "what can I do right now".
fn wants_live(status: Option<&str>) -> Result<bool, AppError> {
    match status {
        None | Some("live") => Ok(true),
        Some("past") => Ok(false),
        Some(_) => Err(AppError::BadRequest(
            "status must be live or past".to_string(),
        )),
    }
}

/// POST /api/admin/polls/{id}/extend — give a live poll more time (admin only)
async fn extend_poll(
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    path: web::Path<i64>,
    body: web::Json<AdjustBody>,
) -> Result<HttpResponse, AppError> {
    adjust_poll(state, admin, path.into_inner(), body.into_inner(), Change::Extend).await
}

/// POST /api/admin/polls/{id}/shorten — bring a live poll's closing time
/// forward (admin only). The poll must still be open afterwards: closing it
/// now is what ending it early is for.
async fn shorten_poll(
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    path: web::Path<i64>,
    body: web::Json<AdjustBody>,
) -> Result<HttpResponse, AppError> {
    adjust_poll(state, admin, path.into_inner(), body.into_inner(), Change::Shorten).await
}

/// Moves a live poll's closing time by `body.by` in the direction of `change`.
async fn adjust_poll(
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    poll_id: i64,
    body: AdjustBody,
    change: Change,
) -> Result<HttpResponse, AppError> {
    let by = match body.by.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => TimeStep::parse(raw),
    }
    .ok_or_else(|| {
        AppError::BadRequest(format!("by must be one of: {}", TimeStep::allowed()))
    })?;

    // Required, not optional: the change is relative, and the server has to
    // know what the admin believed it was relative to
    let seen = body
        .closes_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::BadRequest(
                "closesAt is required: the closing time the change applies to".to_string(),
            )
        })?;

    let row = load_one(&state.pool, poll_id).await?;
    let at = now();

    let target = adjusted_closing(row.ended_at, row.closes_at, seen, by, change, at)
        .map_err(|refusal| AppError::Conflict(refusal.message().to_string()))?;

    // Every condition checked above is repeated in the WHERE clause, so this
    // is one atomic compare-and-set. The poll cannot be ended, run out, or be
    // moved by someone else between the read and this write and still have
    // the write land on top of the old value. A shortened target was already
    // checked to be after `at`, the same instant bound here.
    let result = sqlx::query(
        "UPDATE polls SET closes_at = ?
         WHERE id = ? AND ended_at IS NULL AND closes_at = ? AND closes_at > ?",
    )
    .bind(target)
    .bind(poll_id)
    .bind(row.closes_at)
    .bind(at)
    .execute(&state.pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::Conflict(format!(
            "This poll changed while you were {} it. Refresh and try again.",
            change.doing()
        )));
    }

    log::info!(
        "poll {} {} by {} by {} (now closes {})",
        poll_id,
        change.done(),
        by.as_str(),
        admin.username,
        rfc3339(target)
    );

    let row = load_one(&state.pool, poll_id).await?;
    let out = poll_response(&state.pool, vec![row], None).await?;

    out.into_iter()
        .next()
        .map(|poll| HttpResponse::Ok().json(poll))
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

/// GET /api/admin/polls?status=live|past&page=N — browse polls (admin only)
pub(crate) async fn list_polls_admin(
    state: web::Data<AppState>,
    _admin: Require<perm::PollsManage>,
    query: web::Query<ListQuery>,
) -> Result<HttpResponse, AppError> {
    let live = wants_live(query.status.as_deref())?;

    let page = query.page.unwrap_or(1).max(1);
    let at = now();

    // Live polls are ordered by how soon they close, so the ones needing
    // attention are at the top and permanent ones -- which never need it --
    // sort last. Past polls are newest first.
    let (where_sql, order_sql) = if live {
        (
            "ended_at IS NULL AND (closes_at IS NULL OR closes_at > ?)",
            "ORDER BY closes_at IS NULL, closes_at ASC, id DESC",
        )
    } else {
        (
            "ended_at IS NOT NULL OR (closes_at IS NOT NULL AND closes_at <= ?)",
            "ORDER BY COALESCE(ended_at, closes_at) DESC, id DESC",
        )
    };

    let total: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM polls WHERE {where_sql}"))
        .bind(at)
        .fetch_one(&state.pool)
        .await?;
    let total = total.0;

    let pages = ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
    let page = page.min(pages);

    let rows: Vec<PollRow> = sqlx::query_as(&format!(
        "SELECT {POLL_COLUMNS} FROM polls WHERE {where_sql} {order_sql} LIMIT ? OFFSET ?"
    ))
    .bind(at)
    .bind(PAGE_SIZE)
    .bind((page - 1) * PAGE_SIZE)
    .fetch_all(&state.pool)
    .await?;

    let out = poll_response(&state.pool, rows, None).await?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "polls": out,
        "page": page,
        "pages": pages,
        "total": total,
    })))
}

/// How many closed polls the player-facing listing hands back.
///
/// Not pagination: this is the "what did we decide" view, not an archive, and
/// nobody scrolls past two dozen finished polls. The admin listing is the one
/// that pages through everything.
const PAST_LIMIT: i64 = 25;

/// GET /api/polls?status=live|past — polls this account may answer, or the
/// closed ones it was entitled to answer
///
/// Eligibility governs both halves: a poll you could never have voted on does
/// not appear once it closes either.
async fn list_my_polls(
    state: web::Data<AppState>,
    auth: AuthUser,
    query: web::Query<ListQuery>,
) -> Result<HttpResponse, AppError> {
    let live = wants_live(query.status.as_deref())?;
    let (user_id, flags) = viewer(&state.pool, &auth).await?;

    let codes = audiences_for(flags);
    let marks = placeholders(codes.len());

    // The liveness test is parenthesised because it is ANDed with the audience
    // and exclusion checks -- without the brackets the `OR` in the past branch
    // would swallow them and show every closed poll to everyone.
    let (when_sql, order_sql, limit_sql) = if live {
        (
            "(p.ended_at IS NULL AND (p.closes_at IS NULL OR p.closes_at > ?))",
            "ORDER BY p.closes_at IS NULL, p.closes_at ASC, p.id DESC",
            String::new(),
        )
    } else {
        (
            "(p.ended_at IS NOT NULL OR (p.closes_at IS NOT NULL AND p.closes_at <= ?))",
            "ORDER BY COALESCE(p.ended_at, p.closes_at) DESC, p.id DESC",
            format!("LIMIT {PAST_LIMIT}"),
        )
    };

    let sql = format!(
        "SELECT {POLL_COLUMNS} FROM polls p
         WHERE {when_sql}
           AND NOT EXISTS (
                 SELECT 1 FROM poll_exclusions e
                 WHERE e.poll_id = p.id AND e.user_id = ?)
           AND EXISTS (
                 SELECT 1 FROM poll_audience a
                 WHERE a.poll_id = p.id AND a.audience IN ({marks}))
         {order_sql} {limit_sql}"
    );
    let mut q = sqlx::query_as::<_, PollRow>(&sql).bind(now()).bind(&user_id);
    for code in &codes {
        q = q.bind(code);
    }

    let rows = q.fetch_all(&state.pool).await?;
    let out = poll_response(&state.pool, rows, Some(&user_id)).await?;

    // How many polls of this half exist that this account was filtered out of.
    //
    // An empty list is otherwise three different situations wearing the same
    // face: nobody has opened a poll, none of the open ones are for you, and
    // you were excluded from every one of them. The page said "Nothing open
    // right now" to all three, so an account that had silently stopped
    // matching any audience looked exactly like a quiet week -- which is how
    // one went unnoticed until somebody complained. Only counted when the
    // visible list is empty, because that is the only time it changes what the
    // page says.
    //
    // A bare number, never the titles: which polls exist and who else was kept
    // out is not this caller's business, for the same reason `excludedCount`
    // is a count.
    let hidden = if out.is_empty() {
        let total: (i64,) = sqlx::query_as(&format!(
            "SELECT COUNT(*) FROM polls p WHERE {when_sql}"
        ))
        .bind(now())
        .fetch_one(&state.pool)
        .await?;
        total.0
    } else {
        0
    };

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "polls": out,
        // Saves the page a second request purely to learn whose session it is.
        // The caller's own name is not a disclosure -- they typed it to log in.
        "you": auth.username,
        "hiddenCount": hidden,
    })))
}

/// GET /api/polls/{id} — one poll, with results and your own answer
async fn get_poll(
    state: web::Data<AppState>,
    auth: AuthUser,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let poll_id = path.into_inner();
    let (user_id, flags) = viewer(&state.pool, &auth).await?;
    let row = load_one(&state.pool, poll_id).await?;

    // Eligibility gates reading; being open gates voting. Nothing here checks
    // whether the poll has closed, deliberately -- a finished poll stays
    // readable to the people it was for, which is the point of keeping past
    // results at all.
    if let Some(refusal) = eligibility(&state.pool, poll_id, &user_id, flags).await? {
        return Err(AppError::Forbidden(refusal.message().to_string()));
    }

    let out = poll_response(&state.pool, vec![row], Some(&user_id)).await?;

    out.into_iter()
        .next()
        .map(|poll| HttpResponse::Ok().json(poll))
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

/// GET /api/polls/{id}/access — may this account vote on this poll?
///
/// Shaped like `routes::auth::access`: 200 when allowed, 403 when not, and
/// `allowed` present in the body either way so one branch of frontend code
/// reads both. `reason` and `eligible` are separate so the caller can tell
/// "not for you" from "you were eligible, but it has closed".
async fn poll_access(
    state: web::Data<AppState>,
    auth: AuthUser,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let poll_id = path.into_inner();
    let (user_id, flags) = viewer(&state.pool, &auth).await?;
    let row = load_one(&state.pool, poll_id).await?;

    let open = polls::is_live(row.ended_at, row.closes_at, now());
    let refusal = eligibility(&state.pool, poll_id, &user_id, flags)
        .await?
        .or(if open { None } else { Some(Refusal::Closed) });

    let selected: Vec<(i64,)> =
        sqlx::query_as("SELECT option_id FROM poll_votes WHERE poll_id = ? AND user_id = ?")
            .bind(poll_id)
            .bind(&user_id)
            .fetch_all(&state.pool)
            .await?;
    let selected: Vec<i64> = selected.into_iter().map(|(id,)| id).collect();

    // A form answered only on its date questions has nothing in poll_votes.
    let has_dates = row.is_form()
        && sqlx::query_as::<_, (i64,)>(
            "SELECT 1 FROM poll_date_answers WHERE poll_id = ? AND user_id = ? LIMIT 1",
        )
        .bind(poll_id)
        .bind(&user_id)
        .fetch_optional(&state.pool)
        .await?
        .is_some();

    let body = serde_json::json!({
        "allowed": refusal.is_none(),
        "reason": refusal.map(|r| r.as_str()).unwrap_or("ok"),
        "eligible": !matches!(refusal, Some(Refusal::Excluded) | Some(Refusal::NotEligible)),
        "open": open,
        "hasVoted": !selected.is_empty() || has_dates,
        "kind": row.kind,
        "allowMultiple": row.allow_multiple,
        "selected": selected,
    });

    Ok(match refusal {
        None => HttpResponse::Ok().json(body),
        Some(_) => HttpResponse::Forbidden().json(body),
    })
}

// ---------------------------------------------------------------------------
// Voting
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct VoteBody {
    /// A poll's answer.
    #[serde(rename = "optionIds", default)]
    option_ids: Vec<i64>,
    /// A form's answers, one entry per question answered.
    answers: Option<Vec<AnswerBody>>,
}

/// One question's answer on a form.
#[derive(Debug, Default, Deserialize)]
pub struct AnswerBody {
    #[serde(rename = "questionId")]
    question_id: i64,
    /// For a choice question.
    #[serde(rename = "optionIds", default)]
    option_ids: Vec<i64>,
    /// For a date question, each `YYYY-MM-DD`.
    #[serde(default)]
    dates: Vec<String>,
}

/// A form question as voting needs it: its rules and which options are its.
#[derive(Debug, Clone)]
struct QuestionSpec {
    id: i64,
    kind: QuestionKind,
    prompt: String,
    required: bool,
    allow_multiple: bool,
    cap: Option<DateCap>,
    options: Vec<i64>,
}

/// What a form ballot stores: options for `poll_votes`, dates for
/// `poll_date_answers`.
#[derive(Debug, Default, PartialEq, Eq)]
struct FormBallot {
    options: Vec<i64>,
    dates: Vec<(i64, NaiveDate)>,
}

/// Reduces a form's submitted answers to what will be stored, or says why not.
///
/// The same spirit as [`normalise_choice`], question by question: a repeated
/// pick folds, but anything that disagrees with the question -- an option from
/// another question, a date outside the window, two answers where one is
/// allowed -- is refused rather than quietly trimmed into something the voter
/// did not send. An answer with nothing in it counts as skipping the question,
/// which is fine for an optional one.
fn normalise_form_answers(
    questions: &[QuestionSpec],
    answers: &[AnswerBody],
) -> Result<FormBallot, String> {
    let mut ballot = FormBallot::default();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut answered: HashSet<i64> = HashSet::new();

    for answer in answers {
        let question = questions
            .iter()
            .find(|q| q.id == answer.question_id)
            .ok_or_else(|| "That question is not part of this form".to_string())?;

        if !seen.insert(question.id) {
            return Err(format!("\"{}\" was answered twice", question.prompt));
        }

        match question.kind {
            QuestionKind::Choice => {
                if !answer.dates.is_empty() {
                    return Err(format!("\"{}\" takes options, not dates", question.prompt));
                }
                if answer.option_ids.is_empty() {
                    continue;
                }
                let chosen = normalise_choice(&answer.option_ids, question.allow_multiple)
                    .map_err(|e| format!("\"{}\": {e}", question.prompt))?;
                // Every option must belong to *this* question -- not merely to
                // this form, or an answer could land on a question it was never
                // given for.
                if chosen.iter().any(|id| !question.options.contains(id)) {
                    return Err(format!(
                        "\"{}\": those options do not belong to this question",
                        question.prompt
                    ));
                }
                ballot.options.extend(chosen);
            }
            QuestionKind::Date => {
                if !answer.option_ids.is_empty() {
                    return Err(format!("\"{}\" takes dates, not options", question.prompt));
                }
                if answer.dates.is_empty() {
                    continue;
                }
                let mut dates: Vec<NaiveDate> = Vec::new();
                for raw in &answer.dates {
                    let date = polls::parse_date(raw).ok_or_else(|| {
                        format!("\"{}\": dates must be written YYYY-MM-DD", question.prompt)
                    })?;
                    if let Some(cap) = question.cap {
                        if !cap.contains(date) {
                            return Err(format!(
                                "\"{}\": pick a date from {} to {}",
                                question.prompt,
                                polls::format_date(cap.earliest()),
                                polls::format_date(cap.latest())
                            ));
                        }
                    }
                    if !dates.contains(&date) {
                        dates.push(date);
                    }
                }
                if !question.allow_multiple && dates.len() > 1 {
                    return Err(format!("\"{}\" accepts one date", question.prompt));
                }
                if dates.len() > MAX_DATE_PICKS {
                    return Err(format!(
                        "\"{}\": at most {MAX_DATE_PICKS} dates can be picked",
                        question.prompt
                    ));
                }
                ballot.dates.extend(dates.into_iter().map(|d| (question.id, d)));
            }
        }
        answered.insert(question.id);
    }

    if let Some(missing) = questions
        .iter()
        .find(|q| q.required && !answered.contains(&q.id))
    {
        return Err(format!("\"{}\" needs an answer", missing.prompt));
    }
    if answered.is_empty() {
        return Err("Answer at least one question".to_string());
    }

    Ok(ballot)
}

/// Loads a form's questions with the options each one owns.
async fn question_specs(
    pool: &sqlx::MySqlPool,
    poll_id: i64,
) -> Result<Vec<QuestionSpec>, AppError> {
    let ids = [poll_id];
    let questions = load_questions(pool, &ids, "?").await?;

    let options: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT question_id, id FROM poll_options
         WHERE poll_id = ? AND question_id IS NOT NULL",
    )
    .bind(poll_id)
    .fetch_all(pool)
    .await?;

    // A question whose kind this build does not recognise cannot be answered,
    // so it is left out rather than guessed at. Nothing writes one today.
    Ok(questions
        .iter()
        .filter_map(|q| {
            Some(QuestionSpec {
                id: q.id,
                kind: q.kind?,
                prompt: q.prompt.clone(),
                required: q.required,
                allow_multiple: q.allow_multiple,
                cap: q.cap(),
                options: options
                    .iter()
                    .filter(|(question, _)| *question == q.id)
                    .map(|(_, id)| *id)
                    .collect(),
            })
        })
        .collect())
}

/// Reduces a submitted set of choices to what will be stored.
///
/// Duplicates are folded rather than refused -- picking the same option twice
/// means the same thing as picking it once -- but an empty ballot is a
/// mistake, and more than one choice on a single-answer poll is a client bug
/// that must not be resolved by quietly keeping whichever came first.
fn normalise_choice(ids: &[i64], allow_multiple: bool) -> Result<Vec<i64>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if seen.insert(*id) {
            out.push(*id);
        }
    }

    if out.is_empty() {
        return Err("Choose an option".to_string());
    }
    if !allow_multiple && out.len() > 1 {
        return Err("This poll accepts one answer".to_string());
    }
    if out.len() > MAX_OPTIONS {
        return Err(format!("At most {MAX_OPTIONS} options can be chosen"));
    }

    Ok(out)
}

/// POST /api/polls/{id}/vote — cast or change your answer
async fn cast_vote(
    state: web::Data<AppState>,
    auth: AuthUser,
    path: web::Path<i64>,
    body: web::Json<VoteBody>,
) -> Result<HttpResponse, AppError> {
    let poll_id = path.into_inner();
    let (user_id, flags) = viewer(&state.pool, &auth).await?;
    let row = load_one(&state.pool, poll_id).await?;

    if let Some(refusal) = eligibility(&state.pool, poll_id, &user_id, flags).await? {
        return Err(AppError::Forbidden(refusal.message().to_string()));
    }

    if !polls::is_live(row.ended_at, row.closes_at, now()) {
        return Err(AppError::Conflict(Refusal::Closed.message().to_string()));
    }

    if row.is_form() {
        return cast_form_answers(&state, &row, &user_id, &body).await;
    }
    if body.answers.is_some() {
        return Err(AppError::BadRequest(
            "This poll asks one question: send optionIds".to_string(),
        ));
    }

    let chosen = normalise_choice(&body.option_ids, row.allow_multiple)
        .map_err(AppError::BadRequest)?;

    // Every chosen option must belong to *this* poll. Without this an id from
    // another poll would be accepted and counted somewhere nobody is looking.
    let marks = placeholders(chosen.len());
    let sql = format!("SELECT id FROM poll_options WHERE poll_id = ? AND id IN ({marks})");
    let mut q = sqlx::query_as::<_, (i64,)>(&sql).bind(poll_id);
    for id in &chosen {
        q = q.bind(id);
    }
    if q.fetch_all(&state.pool).await?.len() != chosen.len() {
        return Err(AppError::BadRequest(
            "Those options do not belong to this poll".to_string(),
        ));
    }

    // Replace the ballot rather than amend it, so a first vote and a changed
    // vote are the same two statements for both kinds of poll.
    //
    // In a transaction: between the delete and the insert the voter has no
    // vote at all, and a failure there would silently discard an answer they
    // had already given.
    let mut tx = state.pool.begin().await?;

    sqlx::query("DELETE FROM poll_votes WHERE poll_id = ? AND user_id = ?")
        .bind(poll_id)
        .bind(&user_id)
        .execute(&mut *tx)
        .await?;

    let values = (0..chosen.len())
        .map(|_| "(?,?,?)")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("INSERT INTO poll_votes (poll_id, user_id, option_id) VALUES {values}");
    let mut q = sqlx::query(&sql);
    for option_id in &chosen {
        q = q.bind(poll_id).bind(&user_id).bind(option_id);
    }
    q.execute(&mut *tx).await?;

    tx.commit().await?;

    // Reload rather than adjust a count locally, so what the voter sees is what
    // the database holds.
    let row = load_one(&state.pool, poll_id).await?;
    let out = poll_response(&state.pool, vec![row], Some(&user_id)).await?;

    out.into_iter()
        .next()
        .map(|poll| HttpResponse::Ok().json(poll))
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

/// The form half of `cast_vote`, reached once eligibility and the clock have
/// both been checked.
async fn cast_form_answers(
    state: &web::Data<AppState>,
    row: &PollRow,
    user_id: &str,
    body: &VoteBody,
) -> Result<HttpResponse, AppError> {
    let answers = match &body.answers {
        Some(answers) if body.option_ids.is_empty() => answers,
        _ => {
            return Err(AppError::BadRequest(
                "This is a form: send answers, one per question".to_string(),
            ))
        }
    };

    let questions = question_specs(&state.pool, row.id).await?;
    let ballot = normalise_form_answers(&questions, answers).map_err(AppError::BadRequest)?;

    // Replaced whole, across both tables, for the reason `cast_vote` gives:
    // a changed answer and a first one are the same statements, and a failure
    // part-way must not leave half a ballot behind.
    let mut tx = state.pool.begin().await?;

    sqlx::query("DELETE FROM poll_votes WHERE poll_id = ? AND user_id = ?")
        .bind(row.id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM poll_date_answers WHERE poll_id = ? AND user_id = ?")
        .bind(row.id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    if !ballot.options.is_empty() {
        let values = (0..ballot.options.len())
            .map(|_| "(?,?,?)")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("INSERT INTO poll_votes (poll_id, user_id, option_id) VALUES {values}");
        let mut q = sqlx::query(&sql);
        for option_id in &ballot.options {
            q = q.bind(row.id).bind(user_id).bind(option_id);
        }
        q.execute(&mut *tx).await?;
    }

    if !ballot.dates.is_empty() {
        let values = (0..ballot.dates.len())
            .map(|_| "(?,?,?,?)")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "INSERT INTO poll_date_answers (poll_id, question_id, user_id, answer_date)
             VALUES {values}"
        );
        let mut q = sqlx::query(&sql);
        for (question_id, date) in &ballot.dates {
            q = q.bind(row.id).bind(question_id).bind(user_id).bind(date);
        }
        q.execute(&mut *tx).await?;
    }

    tx.commit().await?;

    let fresh = load_one(&state.pool, row.id).await?;
    let out = poll_response(&state.pool, vec![fresh], Some(user_id)).await?;

    out.into_iter()
        .next()
        .map(|poll| HttpResponse::Ok().json(poll))
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

/// POST /api/admin/polls/{id}/end — close a poll now (admin only)
async fn end_poll(
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let poll_id = path.into_inner();
    let row = load_one(&state.pool, poll_id).await?;

    if !polls::is_live(row.ended_at, row.closes_at, now()) {
        return Err(AppError::Conflict("This poll has already closed".to_string()));
    }

    // `ended_at IS NULL` in the WHERE clause, not just the check above: two
    // admins can press the button at once, and the second must not overwrite
    // the first one's closing time.
    let result = sqlx::query("UPDATE polls SET ended_at = ? WHERE id = ? AND ended_at IS NULL")
        .bind(now())
        .bind(poll_id)
        .execute(&state.pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::Conflict("This poll has already closed".to_string()));
    }

    log::info!("poll {} ended early by {}", poll_id, admin.username);

    let row = load_one(&state.pool, poll_id).await?;
    let out = poll_response(&state.pool, vec![row], None).await?;

    out.into_iter()
        .next()
        .map(|poll| HttpResponse::Ok().json(poll))
        .ok_or_else(|| AppError::NotFound("Poll not found".to_string()))
}

/// DELETE /api/admin/polls/{id} — remove a poll outright (admin only)
///
/// For a poll that should never have existed -- a typo in the question, the
/// wrong audience, a test -- rather than one that has simply run its course:
/// ending keeps the results, this does not. The poll and everything recorded
/// for it go together, since every poll table cascades from `polls`: its
/// questions, options, audiences, exclusions and every answer given. Live and past polls
/// alike; there is no undo.
///
/// Panel only, like the file and season writes: it destroys data no backup
/// keeps, so a request the panel did not send is refused.
async fn delete_poll(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::PollsManage>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    require_panel_header(&req, "Polls can only be deleted from the admin panel")?;

    let poll_id = path.into_inner();
    // Read first so the log says what was lost: the poll itself is gone after.
    let row = load_one(&state.pool, poll_id).await?;
    let (voters,): (i64,) = sqlx::query_as(
        "SELECT COUNT(DISTINCT user_id) FROM (
             SELECT user_id FROM poll_votes WHERE poll_id = ?
             UNION ALL
             SELECT user_id FROM poll_date_answers WHERE poll_id = ?
         ) answers",
    )
    .bind(poll_id)
    .bind(poll_id)
    .fetch_one(&state.pool)
    .await?;

    let result = sqlx::query("DELETE FROM polls WHERE id = ?")
        .bind(poll_id)
        .execute(&state.pool)
        .await?;

    // Someone else deleted it between the read and here.
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Poll not found".to_string()));
    }

    log::info!(
        "poll {} ({:?}, created by {}, {} voters) deleted by {}",
        poll_id,
        row.title,
        row.created_by,
        voters,
        admin.username
    );

    Ok(HttpResponse::Ok().json(serde_json::json!({ "deleted": poll_id })))
}

// Helpers for extending and shortening

/// Which way a closing time is moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Extend,
    Shorten,
}

impl Change {
    fn doing(&self) -> &'static str {
        match self {
            Change::Extend => "extending",
            Change::Shorten => "shortening",
        }
    }

    fn done(&self) -> &'static str {
        match self {
            Change::Extend => "extended",
            Change::Shorten => "shortened",
        }
    }
}

/// How much a closing time is moved by, either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeStep {
    OneHour,
    TwelveHours,
    OneDay,
    ThreeDays,
    SevenDays,
}

impl TimeStep {
    const ALL: [TimeStep; 5] = [
        TimeStep::OneHour,
        TimeStep::TwelveHours,
        TimeStep::OneDay,
        TimeStep::ThreeDays,
        TimeStep::SevenDays,
    ];

    fn parse(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == code)
    }

    fn as_str(&self) -> &'static str {
        match self {
            TimeStep::OneHour => "1h",
            TimeStep::TwelveHours => "12h",
            TimeStep::OneDay => "1d",
            TimeStep::ThreeDays => "3d",
            TimeStep::SevenDays => "7d",
        }
    }

    fn span(&self) -> chrono::Duration {
        match self {
            TimeStep::OneHour => chrono::Duration::hours(1),
            TimeStep::TwelveHours => chrono::Duration::hours(12),
            TimeStep::OneDay => chrono::Duration::days(1),
            TimeStep::ThreeDays => chrono::Duration::days(3),
            TimeStep::SevenDays => chrono::Duration::days(7),
        }
    }

    fn allowed() -> String {
        Self::ALL.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(", ")
    }
}

/// How far a poll's closing time now is from the one it was opened with:
/// positive when extended, negative when shortened. `None` for a permanent
/// poll, which has neither.
fn moved_by(
    duration: Option<&Duration>,
    created_at: NaiveDateTime,
    closes_at: Option<NaiveDateTime>,
) -> Option<chrono::Duration> {
    let natural = duration.and_then(|d| d.closes_at(created_at))?;
    Some(closes_at? - natural)
}

/// More than a second either way, so rounding in storage never counts.
fn was_extended(
    duration: Option<&Duration>,
    created_at: NaiveDateTime,
    closes_at: Option<NaiveDateTime>,
) -> bool {
    moved_by(duration, created_at, closes_at).is_some_and(|d| d > chrono::Duration::seconds(1))
}

fn was_shortened(
    duration: Option<&Duration>,
    created_at: NaiveDateTime,
    closes_at: Option<NaiveDateTime>,
) -> bool {
    moved_by(duration, created_at, closes_at).is_some_and(|d| d < chrono::Duration::seconds(-1))
}

/// Why a poll's closing time cannot be moved
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdjustRefusal {
    Closed,
    Permanent,
    Stale,
    /// Shortening by that much would leave it closed already.
    TooShort,
}

impl AdjustRefusal {
    fn message(&self) -> &'static str {
        match self {
            AdjustRefusal::Closed => "This poll has already closed",
            AdjustRefusal::Permanent => "This poll is permanent, so it has no closing time to move",
            AdjustRefusal::Stale => {
                "This poll's closing time changed since you loaded it. Refresh and try again."
            }
            AdjustRefusal::TooShort => {
                "That is more time than this poll has left. Take off less, or end it early instead."
            }
        }
    }
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/admin/polls")
            .route("", web::post().to(create_poll))
            .route("", web::get().to(list_polls_admin))
            .route("/{id}", web::delete().to(delete_poll))
            .route("/{id}/end", web::post().to(end_poll))
            .route("/{id}/extend", web::post().to(extend_poll))
            .route("/{id}/shorten", web::post().to(shorten_poll)),
    )
    .service(
        web::scope("/polls")
            .route("", web::get().to(list_my_polls))
            .route("/{id}", web::get().to(get_poll))
            .route("/{id}/access", web::get().to(poll_access))
            .route("/{id}/vote", web::post().to(cast_vote)),
    );
}

/// The new closing time or why none
fn adjusted_closing(
    ended_at: Option<NaiveDateTime>,
    closes_at: Option<NaiveDateTime>,
    seen: &str,
    by: TimeStep,
    change: Change,
    at: NaiveDateTime,
) -> Result<NaiveDateTime, AdjustRefusal> {
    if !polls::is_live(ended_at, closes_at, at) {
        return Err(AdjustRefusal::Closed);
    }
    let Some(closes) = closes_at else {
        return Err(AdjustRefusal::Permanent);
    };
    if rfc3339(closes) != seen.trim() {
        return Err(AdjustRefusal::Stale);
    }
    // Moved from the closing time, not from now
    match change {
        Change::Extend => Ok(closes + by.span()),
        Change::Shorten => {
            let target = closes - by.span();
            if target <= at {
                return Err(AdjustRefusal::TooShort);
            }
            Ok(target)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AdjustBody {
    by: Option<String>,
    #[serde(rename = "closesAt")]
    closes_at: Option<String>,
}



#[cfg(test)]
mod tests {
    use super::*;

    fn body(options: &[&str], audiences: &[&str]) -> CreatePollBody {
        CreatePollBody {
            title: Some("New spawn build?".to_string()),
            duration: Some("3d".to_string()),
            options: Some(options.iter().map(|s| s.to_string()).collect()),
            audiences: Some(audiences.iter().map(|s| s.to_string()).collect()),
            ..CreatePollBody::default()
        }
    }

    fn valid() -> CreatePollBody {
        body(&["Medieval", "Modern"], &["members"])
    }

    // ------------------------------------------------------------ placeholders

    #[test]
    fn placeholders_match_the_number_of_values() {
        assert_eq!(placeholders(1), "?");
        assert_eq!(placeholders(3), "?,?,?");
    }

    /// The string is built from a count and holds nothing else -- no quotes, no
    /// values, nothing a caller could have influenced.
    #[test]
    fn placeholders_contain_only_placeholders() {
        let sql = placeholders(5);

        assert_eq!(sql.matches('?').count(), 5);
        assert!(sql.chars().all(|c| c == '?' || c == ','));
    }

    // ------------------------------------------------------------- validation

    #[test]
    fn a_complete_request_is_accepted() {
        let poll = validate_new_poll(&valid()).unwrap();

        assert_eq!(poll.title, "New spawn build?");
        assert_eq!(poll.duration, Duration::ThreeDays);
        assert_eq!(poll.options, vec!["Medieval", "Modern"]);
        assert_eq!(poll.audiences, vec![Audience::Members]);
        assert!(!poll.allow_multiple);
    }

    #[test]
    fn a_title_is_required_and_whitespace_is_not_one() {
        let mut b = valid();
        b.title = None;
        assert!(validate_new_poll(&b).is_err());

        b.title = Some("   ".to_string());
        assert!(validate_new_poll(&b).is_err());
    }

    #[test]
    fn titles_and_options_are_trimmed() {
        let mut b = valid();
        b.title = Some("  Spacey  ".to_string());
        b.options = Some(vec!["  A  ".to_string(), "B".to_string()]);

        let poll = validate_new_poll(&b).unwrap();

        assert_eq!(poll.title, "Spacey");
        assert_eq!(poll.options, vec!["A", "B"]);
    }

    /// The column is VARCHAR(255); without this the database would truncate and
    /// the admin would never be told.
    #[test]
    fn an_over_long_title_is_refused_rather_than_truncated() {
        let mut b = valid();
        b.title = Some("x".repeat(MAX_TITLE + 1));

        assert!(validate_new_poll(&b).is_err());

        b.title = Some("x".repeat(MAX_TITLE));
        assert!(validate_new_poll(&b).is_ok(), "exactly at the limit is fine");
    }

    #[test]
    fn an_empty_description_becomes_none_rather_than_an_empty_string() {
        let mut b = valid();

        b.description = Some("   ".to_string());
        assert_eq!(validate_new_poll(&b).unwrap().description, None);

        b.description = Some(" Concept art in #builds ".to_string());
        assert_eq!(
            validate_new_poll(&b).unwrap().description.as_deref(),
            Some("Concept art in #builds")
        );
    }

    #[test]
    fn the_duration_must_be_one_we_recognise() {
        let mut b = valid();

        b.duration = Some("14d".to_string());
        assert!(validate_new_poll(&b).is_err());

        b.duration = None;
        assert!(validate_new_poll(&b).is_err());

        for good in ["1d", "3d", "7d", "permanent"] {
            b.duration = Some(good.to_string());
            assert!(validate_new_poll(&b).is_ok(), "{good} should be accepted");
        }
    }

    #[test]
    fn a_poll_needs_between_two_and_ten_options() {
        let audiences = ["members"];

        assert!(validate_new_poll(&body(&["Only one"], &audiences)).is_err());
        assert!(validate_new_poll(&body(&["A", "B"], &audiences)).is_ok());

        let ten: Vec<String> = (0..MAX_OPTIONS).map(|i| format!("Option {i}")).collect();
        let refs: Vec<&str> = ten.iter().map(|s| s.as_str()).collect();
        assert!(validate_new_poll(&body(&refs, &audiences)).is_ok());

        let eleven: Vec<String> = (0..MAX_OPTIONS + 1).map(|i| format!("Option {i}")).collect();
        let refs: Vec<&str> = eleven.iter().map(|s| s.as_str()).collect();
        assert!(validate_new_poll(&body(&refs, &audiences)).is_err());
    }

    /// A half-filled row is a mistake in front of the admin's eyes. Dropping it
    /// would publish a different question from the one on screen.
    #[test]
    fn a_blank_option_is_refused_not_skipped() {
        assert!(validate_new_poll(&body(&["Medieval", "  ", "Modern"], &["members"])).is_err());
    }

    /// Two identical options split one answer across two bars, and the result
    /// becomes unreadable.
    #[test]
    fn duplicate_options_are_refused_ignoring_case() {
        assert!(validate_new_poll(&body(&["Medieval", "Modern"], &["members"])).is_ok());
        assert!(validate_new_poll(&body(&["Medieval", "medieval"], &["members"])).is_err());
        assert!(validate_new_poll(&body(&["Medieval", " Medieval "], &["members"])).is_err());
    }

    #[test]
    fn at_least_one_audience_is_required() {
        let mut b = valid();

        b.audiences = Some(vec![]);
        assert!(validate_new_poll(&b).is_err());

        b.audiences = None;
        assert!(validate_new_poll(&b).is_err());
    }

    #[test]
    fn an_unknown_audience_is_refused() {
        let mut b = valid();
        b.audiences = Some(vec!["members".to_string(), "moderators".to_string()]);

        assert!(validate_new_poll(&b).is_err());
    }

    #[test]
    fn repeated_audiences_are_folded() {
        let mut b = valid();
        b.audiences = Some(vec![
            "members".to_string(),
            "members".to_string(),
            "ogs".to_string(),
        ]);

        assert_eq!(
            validate_new_poll(&b).unwrap().audiences,
            vec![Audience::Members, Audience::Ogs]
        );
    }

    // ------------------------------------------------------ audiences_for

    #[test]
    fn every_account_is_in_the_everyone_audience() {
        assert_eq!(audiences_for(Flags::default()), vec!["everyone"]);
    }

    #[test]
    fn an_accounts_flags_become_the_audiences_it_matches() {
        let flags = Flags {
            is_admin: true,
            is_member: false,
            is_og: true,
        };

        assert_eq!(audiences_for(flags), vec!["everyone", "admins", "ogs"]);
    }

    // --------------------------------------------------------- vote choices

    #[test]
    fn a_single_choice_is_kept() {
        assert_eq!(normalise_choice(&[7], false).unwrap(), vec![7]);
    }

    #[test]
    fn an_empty_ballot_is_refused() {
        assert!(normalise_choice(&[], false).is_err());
        assert!(normalise_choice(&[], true).is_err());
    }

    /// Picking the same option twice means what picking it once means, so this
    /// folds rather than refusing -- unlike two *different* options on a
    /// single-answer poll, which is a real disagreement about intent.
    #[test]
    fn repeated_choices_fold_but_keep_their_order() {
        assert_eq!(normalise_choice(&[4, 2, 4, 2], true).unwrap(), vec![4, 2]);
        assert_eq!(
            normalise_choice(&[9, 9, 9], false).unwrap(),
            vec![9],
            "the same option repeated is still one answer"
        );
    }

    #[test]
    fn a_single_answer_poll_refuses_two_different_options() {
        assert!(normalise_choice(&[1, 2], false).is_err());
        assert!(normalise_choice(&[1, 2], true).is_ok());
    }

    #[test]
    fn no_more_choices_than_a_poll_can_have_options() {
        let too_many: Vec<i64> = (1..=(MAX_OPTIONS as i64 + 1)).collect();

        assert!(normalise_choice(&too_many, true).is_err());
    }

    // ------------------------------------------------------------- refusals

    /// These strings reach the frontend, which branches on them to explain
    /// itself. Renaming one turns a specific message into a generic one.
    #[test]
    fn refusal_reasons_have_stable_names() {
        assert_eq!(Refusal::Excluded.as_str(), "excluded");
        assert_eq!(Refusal::NotEligible.as_str(), "not_eligible");
        assert_eq!(Refusal::Closed.as_str(), "closed");
    }

    /// ------------------------------------------------------------ extending
    fn sep25(hour: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 9, 25)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
    }

    #[test]
    fn time_steps_parse_their_own_names_and_nothing_else() {
        for e in TimeStep::ALL {
            assert_eq!(TimeStep::parse(e.as_str()), Some(e));
        }
        assert_eq!(TimeStep::parse("14d"), None);
        assert_eq!(TimeStep::parse(""), None);
        assert_eq!(TimeStep::parse("permanent"), None, "that is ending, not extending");
    }

    /// One more day means one more than it had, not one day from now.
    #[test]
    fn an_extension_is_added_to_the_closing_time_not_to_now() {
        let closes = sep25(20);
        let target = adjusted_closing(
            None,
            Some(closes),
            &rfc3339(closes),
            TimeStep::OneDay,
            Change::Extend,
            sep25(12),
        )
        .unwrap();

        assert_eq!(target, closes + chrono::Duration::days(1));
    }

    #[test]
    fn a_closed_poll_cannot_be_extended() {
        let closes = sep25(10);
        assert_eq!(
            adjusted_closing(
                None,
                Some(closes),
                &rfc3339(closes),
                TimeStep::OneDay,
                Change::Extend,
                sep25(12)
            ),
            Err(AdjustRefusal::Closed),
            "ran out by the clock"
        );

        let closes = sep25(20);
        assert_eq!(
            adjusted_closing(
                Some(sep25(11)),
                Some(closes),
                &rfc3339(closes),
                TimeStep::OneDay,
                Change::Extend,
                sep25(12)
            ),
            Err(AdjustRefusal::Closed),
            "ended by hand, with time still on the clock"
        );
    }

    #[test]
    fn a_permanent_poll_has_nothing_to_extend() {
        assert_eq!(
            adjusted_closing(None, None, "", TimeStep::OneDay, Change::Extend, sep25(12)),
            Err(AdjustRefusal::Permanent)
        );
    }

    /// Two admins each pressing "+1 day" on the same page must not add two.
    #[test]
    fn an_extension_from_an_out_of_date_page_is_refused() {
        let seen = sep25(20);
        let actual = seen + chrono::Duration::days(1);

        assert_eq!(
            adjusted_closing(
                None,
                Some(actual),
                &rfc3339(seen),
                TimeStep::OneDay,
                Change::Extend,
                sep25(12)
            ),
            Err(AdjustRefusal::Stale)
        );
    }

    #[test]
    fn extended_means_later_than_the_poll_was_opened_with() {
        let created = sep25(12);
        let three_days = Duration::parse("3d").unwrap();
        let natural = created + chrono::Duration::days(3);

        assert!(!was_extended(Some(&three_days), created, Some(natural)));
        assert!(was_extended(
            Some(&three_days),
            created,
            Some(natural + chrono::Duration::hours(1))
        ));

        let permanent = Duration::parse("permanent").unwrap();
        assert!(!was_extended(Some(&permanent), created, None));
    }

    #[test]
    fn shortening_takes_time_off_the_closing_time() {
        let closes = sep25(20);
        let target = adjusted_closing(
            None,
            Some(closes),
            &rfc3339(closes),
            TimeStep::OneHour,
            Change::Shorten,
            sep25(12),
        )
        .unwrap();

        assert_eq!(target, sep25(19));
    }

    /// Closing it now is ending it, which has its own button and its own
    /// "ended early" record.
    #[test]
    fn a_poll_cannot_be_shortened_to_now_or_earlier() {
        let closes = sep25(20);
        for at in [sep25(8), sep25(9)] {
            assert_eq!(
                adjusted_closing(
                    None,
                    Some(closes),
                    &rfc3339(closes),
                    TimeStep::TwelveHours,
                    Change::Shorten,
                    at
                ),
                Err(AdjustRefusal::TooShort),
                "8:00 closes exactly at the moment asked; 9:00 would already have closed"
            );
        }
        assert!(adjusted_closing(
            None,
            Some(closes),
            &rfc3339(closes),
            TimeStep::TwelveHours,
            Change::Shorten,
            sep25(7)
        )
        .is_ok());
    }

    #[test]
    fn shortening_is_refused_for_the_same_reasons_as_extending() {
        let closes = sep25(20);
        assert_eq!(
            adjusted_closing(None, None, "", TimeStep::OneHour, Change::Shorten, sep25(12)),
            Err(AdjustRefusal::Permanent)
        );
        assert_eq!(
            adjusted_closing(
                Some(sep25(11)),
                Some(closes),
                &rfc3339(closes),
                TimeStep::OneHour,
                Change::Shorten,
                sep25(12)
            ),
            Err(AdjustRefusal::Closed)
        );
        assert_eq!(
            adjusted_closing(
                None,
                Some(closes),
                &rfc3339(closes + chrono::Duration::hours(1)),
                TimeStep::OneHour,
                Change::Shorten,
                sep25(12)
            ),
            Err(AdjustRefusal::Stale),
            "two admins each taking off an hour must not take off two"
        );
    }

    #[test]
    fn shortened_means_earlier_than_the_poll_was_opened_with() {
        let created = sep25(12);
        let three_days = Duration::parse("3d").unwrap();
        let natural = created + chrono::Duration::days(3);
        let earlier = Some(natural - chrono::Duration::hours(1));

        assert!(!was_shortened(Some(&three_days), created, Some(natural)));
        assert!(was_shortened(Some(&three_days), created, earlier));
        assert!(!was_extended(Some(&three_days), created, earlier));

        let permanent = Duration::parse("permanent").unwrap();
        assert!(!was_shortened(Some(&permanent), created, None));
    }
    // ------------------------------------------------------------------ forms

    fn choice(prompt: &str, options: &[&str]) -> QuestionBody {
        QuestionBody {
            kind: Some("choice".to_string()),
            prompt: Some(prompt.to_string()),
            options: Some(options.iter().map(|s| s.to_string()).collect()),
            ..QuestionBody::default()
        }
    }

    fn date(prompt: &str, min: &str, max: &str) -> QuestionBody {
        QuestionBody {
            kind: Some("date".to_string()),
            prompt: Some(prompt.to_string()),
            min_date: Some(min.to_string()),
            max_date: Some(max.to_string()),
            ..QuestionBody::default()
        }
    }

    fn form(questions: Vec<QuestionBody>) -> CreatePollBody {
        CreatePollBody {
            kind: Some("form".to_string()),
            title: Some("Season 9 launch".to_string()),
            duration: Some("7d".to_string()),
            questions: Some(questions),
            audiences: Some(vec!["members".to_string()]),
            ..CreatePollBody::default()
        }
    }

    fn day(s: &str) -> NaiveDate {
        polls::parse_date(s).unwrap()
    }

    /// Every client written before forms existed sends no kind at all.
    #[test]
    fn a_request_with_no_kind_is_a_poll() {
        let poll = validate_new_poll(&valid()).unwrap();
        assert_eq!(poll.kind, Kind::Poll);
        assert!(poll.questions.is_empty());
    }

    #[test]
    fn a_form_with_a_choice_and_a_date_question_is_accepted() {
        let new = validate_new_poll(&form(vec![
            choice("Modpack?", &["Heavy", "Light"]),
            date("Launch day?", "2026-12-01", "2026-12-31"),
        ]))
        .unwrap();

        assert_eq!(new.kind, Kind::Form);
        assert!(new.options.is_empty(), "a form's options live on its questions");
        assert_eq!(new.questions.len(), 2);

        assert_eq!(new.questions[0].kind, QuestionKind::Choice);
        assert_eq!(new.questions[0].options, vec!["Heavy", "Light"]);
        assert_eq!(new.questions[0].cap, None);
        assert!(new.questions[0].required, "required unless said otherwise");

        assert_eq!(new.questions[1].kind, QuestionKind::Date);
        assert!(new.questions[1].options.is_empty());
        let cap = new.questions[1].cap.expect("a date question has a window");
        assert_eq!(cap.earliest(), day("2026-12-01"));
        assert_eq!(cap.latest(), day("2026-12-31"));
    }

    /// A form of one date question is how a "pick a date" poll is made.
    #[test]
    fn a_form_may_ask_a_single_question() {
        assert!(validate_new_poll(&form(vec![date("When?", "2026-12-01", "2026-12-07")])).is_ok());
    }

    #[test]
    fn a_form_needs_between_one_and_ten_questions() {
        assert!(validate_new_poll(&form(vec![])).is_err());

        let ten = (0..MAX_QUESTIONS)
            .map(|i| choice(&format!("Q{i}"), &["A", "B"]))
            .collect();
        assert!(validate_new_poll(&form(ten)).is_ok());

        let eleven = (0..=MAX_QUESTIONS)
            .map(|i| choice(&format!("Q{i}"), &["A", "B"]))
            .collect();
        assert!(validate_new_poll(&form(eleven)).is_err());
    }

    /// Mixing the two shapes means the client sent something other than what
    /// the admin was looking at, so neither half is quietly dropped.
    #[test]
    fn the_two_shapes_are_refused_when_mixed() {
        let mut b = form(vec![choice("Q", &["A", "B"])]);
        b.options = Some(vec!["Stray".to_string(), "Options".to_string()]);
        assert!(validate_new_poll(&b).is_err(), "a form with top-level options");

        let mut b = form(vec![choice("Q", &["A", "B"])]);
        b.allow_multiple = true;
        assert!(validate_new_poll(&b).is_err(), "multiple answers are per question on a form");

        let mut b = valid();
        b.questions = Some(vec![choice("Q", &["A", "B"])]);
        assert!(validate_new_poll(&b).is_err(), "a poll with questions");
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        let mut b = valid();
        b.kind = Some("survey".to_string());
        assert!(validate_new_poll(&b).is_err());

        let mut q = choice("Q", &["A", "B"]);
        q.kind = Some("text".to_string());
        assert!(validate_new_poll(&form(vec![q])).is_err());

        let mut q = choice("Q", &["A", "B"]);
        q.kind = None;
        assert!(validate_new_poll(&form(vec![q])).is_err(), "a question must say what it takes");
    }

    #[test]
    fn errors_name_the_question_they_are_about() {
        let err = validate_new_poll(&form(vec![
            choice("Fine", &["A", "B"]),
            choice("Broken", &["Only one"]),
        ]))
        .unwrap_err();

        assert!(err.starts_with("Question 2:"), "{err}");
        assert!(err.contains("choice question"), "not \"a poll\": {err}");
    }

    #[test]
    fn a_question_needs_a_prompt_and_may_not_repeat_another() {
        assert!(validate_new_poll(&form(vec![choice("   ", &["A", "B"])])).is_err());
        assert!(validate_new_poll(&form(vec![
            choice("Modpack?", &["A", "B"]),
            choice("modpack?", &["C", "D"]),
        ]))
        .is_err());
    }

    #[test]
    fn a_choice_question_follows_the_same_option_rules_as_a_poll() {
        assert!(validate_new_poll(&form(vec![choice("Q", &["A", " "])])).is_err(), "blank");
        assert!(validate_new_poll(&form(vec![choice("Q", &["A", "a"])])).is_err(), "duplicate");

        let mut q = choice("Q", &["A", "B"]);
        q.min_date = Some("2026-12-01".to_string());
        assert!(validate_new_poll(&form(vec![q])).is_err(), "a choice question has no dates");
    }

    /// The caps are the point of a date question: without them the result is
    /// a scatter of stray dates nobody can read.
    #[test]
    fn a_date_question_needs_both_caps_in_order() {
        let mut q = date("When?", "2026-12-01", "2026-12-31");
        q.max_date = None;
        assert!(validate_new_poll(&form(vec![q])).is_err(), "no latest date");

        let mut q = date("When?", "2026-12-01", "2026-12-31");
        q.min_date = Some("".to_string());
        assert!(validate_new_poll(&form(vec![q])).is_err(), "a blank earliest date");

        assert!(
            validate_new_poll(&form(vec![date("When?", "2026-12-31", "2026-12-01")])).is_err(),
            "ending before it starts"
        );
        assert!(
            validate_new_poll(&form(vec![date("When?", "2026-12-1", "2026-12-31")])).is_err(),
            "a loosely written date"
        );
        assert!(
            validate_new_poll(&form(vec![date("When?", "2026-01-01", "2027-06-01")])).is_err(),
            "wider than a year"
        );

        let mut q = date("When?", "2026-12-01", "2026-12-31");
        q.options = Some(vec!["A".to_string(), "B".to_string()]);
        assert!(validate_new_poll(&form(vec![q])).is_err(), "a date question has no options");
    }

    #[test]
    fn an_optional_question_says_so() {
        let mut q = date("Backup day?", "2026-12-01", "2026-12-31");
        q.required = Some(false);
        let new = validate_new_poll(&form(vec![choice("Q", &["A", "B"]), q])).unwrap();
        assert!(!new.questions[1].required);
    }

    // ---------------------------------------------------------- form answers

    fn specs() -> Vec<QuestionSpec> {
        vec![
            QuestionSpec {
                id: 1,
                kind: QuestionKind::Choice,
                prompt: "Modpack?".to_string(),
                required: true,
                allow_multiple: false,
                cap: None,
                options: vec![10, 11],
            },
            QuestionSpec {
                id: 2,
                kind: QuestionKind::Date,
                prompt: "Launch day?".to_string(),
                required: true,
                allow_multiple: false,
                cap: Some(DateCap::new(day("2026-12-01"), day("2026-12-31")).unwrap()),
                options: vec![],
            },
            QuestionSpec {
                id: 3,
                kind: QuestionKind::Date,
                prompt: "Which days can you make?".to_string(),
                required: false,
                allow_multiple: true,
                cap: Some(DateCap::new(day("2026-12-01"), day("2026-12-31")).unwrap()),
                options: vec![],
            },
        ]
    }

    fn pick(question_id: i64, options: &[i64]) -> AnswerBody {
        AnswerBody { question_id, option_ids: options.to_vec(), ..AnswerBody::default() }
    }

    fn on(question_id: i64, dates: &[&str]) -> AnswerBody {
        AnswerBody {
            question_id,
            dates: dates.iter().map(|s| s.to_string()).collect(),
            ..AnswerBody::default()
        }
    }

    #[test]
    fn a_complete_form_ballot_is_split_into_options_and_dates() {
        let ballot = normalise_form_answers(
            &specs(),
            &[pick(1, &[11]), on(2, &["2026-12-05"]), on(3, &["2026-12-06", "2026-12-07"])],
        )
        .unwrap();

        assert_eq!(ballot.options, vec![11]);
        assert_eq!(
            ballot.dates,
            vec![
                (2, day("2026-12-05")),
                (3, day("2026-12-06")),
                (3, day("2026-12-07")),
            ]
        );
    }

    #[test]
    fn an_optional_question_may_be_skipped_but_a_required_one_may_not() {
        assert!(normalise_form_answers(&specs(), &[pick(1, &[10]), on(2, &["2026-12-05"])]).is_ok());
        assert!(
            normalise_form_answers(&specs(), &[pick(1, &[10]), on(2, &["2026-12-05"]), on(3, &[])])
                .is_ok(),
            "an empty answer is a skip"
        );

        let err = normalise_form_answers(&specs(), &[pick(1, &[10])]).unwrap_err();
        assert!(err.contains("Launch day?"), "says which question is missing: {err}");

        let err = normalise_form_answers(&specs(), &[pick(1, &[10]), on(2, &[])]).unwrap_err();
        assert!(err.contains("Launch day?"), "an empty answer to a required question: {err}");
    }

    #[test]
    fn a_form_with_nothing_answered_is_refused_even_when_all_optional() {
        let mut all_optional = specs();
        for q in &mut all_optional {
            q.required = false;
        }
        assert!(normalise_form_answers(&all_optional, &[]).is_err());
        assert!(normalise_form_answers(&all_optional, &[on(3, &[])]).is_err());
    }

    /// The caps are enforced on the way in, not just drawn in the picker.
    #[test]
    fn a_date_outside_the_window_is_refused() {
        let ok = |d: &str| normalise_form_answers(&specs(), &[pick(1, &[10]), on(2, &[d])]);

        assert!(ok("2026-12-01").is_ok(), "the earliest day itself");
        assert!(ok("2026-12-31").is_ok(), "the latest day itself");
        assert!(ok("2026-11-30").is_err(), "a day before");
        assert!(ok("2027-01-01").is_err(), "a day after");
        assert!(ok("2026-12-05T12:00:00Z").is_err(), "a date with a time on it");
        assert!(ok("tomorrow").is_err());
    }

    #[test]
    fn a_single_date_question_takes_one_date_and_repeats_fold() {
        let base = |dates: &[&str]| normalise_form_answers(&specs(), &[pick(1, &[10]), on(2, dates)]);

        assert!(base(&["2026-12-05", "2026-12-06"]).is_err(), "two different dates");
        assert_eq!(
            base(&["2026-12-05", "2026-12-05"]).unwrap().dates,
            vec![(2, day("2026-12-05"))],
            "the same date twice is one date"
        );
    }

    #[test]
    fn a_multi_date_question_is_capped_at_a_month_of_picks() {
        let mut specs = specs();
        specs[2].cap = Some(DateCap::new(day("2026-01-01"), day("2026-12-31")).unwrap());
        let many: Vec<String> = (1..=MAX_DATE_PICKS as u32 + 1)
            .map(|i| polls::format_date(day("2026-01-01") + chrono::Duration::days(i as i64)))
            .collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();

        let answers = |dates: &[&str]| {
            vec![pick(1, &[10]), on(2, &["2026-12-05"]), on(3, dates)]
        };
        assert!(normalise_form_answers(&specs, &answers(&refs[..MAX_DATE_PICKS])).is_ok());
        assert!(normalise_form_answers(&specs, &answers(&refs)).is_err());
    }

    /// An option id from another question on the same form must not count:
    /// it would land on a question the voter never answered.
    #[test]
    fn an_option_from_another_question_is_refused() {
        let mut specs = specs();
        specs.push(QuestionSpec {
            id: 4,
            kind: QuestionKind::Choice,
            prompt: "Difficulty?".to_string(),
            required: false,
            allow_multiple: false,
            cap: None,
            options: vec![20, 21],
        });

        assert!(normalise_form_answers(
            &specs,
            &[pick(1, &[20]), on(2, &["2026-12-05"])]
        )
        .is_err());
    }

    #[test]
    fn an_answer_must_suit_its_question() {
        assert!(
            normalise_form_answers(&specs(), &[on(1, &["2026-12-05"]), on(2, &["2026-12-05"])])
                .is_err(),
            "dates for a choice question"
        );
        assert!(
            normalise_form_answers(&specs(), &[pick(1, &[10]), pick(2, &[10])]).is_err(),
            "options for a date question"
        );
        assert!(
            normalise_form_answers(&specs(), &[pick(1, &[10, 11]), on(2, &["2026-12-05"])])
                .is_err(),
            "two options on a single-answer question"
        );
    }

    #[test]
    fn a_question_answered_twice_or_not_on_the_form_is_refused() {
        assert!(normalise_form_answers(
            &specs(),
            &[pick(1, &[10]), pick(1, &[11]), on(2, &["2026-12-05"])]
        )
        .is_err());
        assert!(normalise_form_answers(
            &specs(),
            &[pick(1, &[10]), on(2, &["2026-12-05"]), pick(99, &[1])]
        )
        .is_err());
    }

    #[test]
    fn leaders_need_more_than_zero_votes() {
        assert_eq!(mark_leaders(&[2, 5, 5]), vec![false, true, true]);
        assert_eq!(mark_leaders(&[0, 0]), vec![false, false]);
        assert_eq!(mark_leaders(&[]), Vec::<bool>::new());
    }
}
