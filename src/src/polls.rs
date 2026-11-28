//! The parts of polling that are decisions rather than queries.
//!
//! How long a poll runs, who is allowed to answer it, and what a result bar
//! means are all things worth being sure about, so they live here as plain
//! functions with no database behind them. `routes::polls` does the SQL and
//! calls into this.

use chrono::{NaiveDate, NaiveDateTime};

/// How many answers a poll may offer.
///
/// Two because a one-option poll asks nothing, ten because past that the bars
/// stop being readable and the question probably wants splitting.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 10;

/// How many questions a form may ask.
///
/// One is allowed on purpose: a form holding a single date question is how a
/// "pick a date" poll is made. Ten for the same reason options stop at ten --
/// past that, people stop reading and start clicking.
pub const MIN_QUESTIONS: usize = 1;
pub const MAX_QUESTIONS: usize = 10;

/// The widest window a date question may offer, counted in days and
/// including both ends -- so a whole leap year fits exactly.
pub const MAX_DATE_SPAN_DAYS: i64 = 366;

/// How many dates one person may pick on a multi-date question. A month of
/// availability, which is what "which days can you make?" usually means.
pub const MAX_DATE_PICKS: usize = 31;

/// Whether a poll asks one question or is a form of several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One question, its options on the poll itself. Every poll created before
    /// forms existed is one of these, which is why it is the column default.
    Poll,
    /// Several questions, each with its own options or date window.
    Form,
}

impl Kind {
    /// The spelling stored in `polls.kind`. Pinned by a test for the same
    /// reason as [`Duration::as_str`].
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Poll => "poll",
            Kind::Form => "form",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "poll" => Some(Kind::Poll),
            "form" => Some(Kind::Form),
            _ => None,
        }
    }

    pub fn allowed() -> &'static str {
        "poll, form"
    }
}

/// What sort of answer a form question takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionKind {
    /// Pick from a list the admin wrote, exactly like a single poll.
    Choice,
    /// Pick a calendar date inside the question's [`DateCap`].
    Date,
}

impl QuestionKind {
    /// The spelling stored in `poll_questions.kind`. Pinned by a test.
    pub fn as_str(&self) -> &'static str {
        match self {
            QuestionKind::Choice => "choice",
            QuestionKind::Date => "date",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "choice" => Some(QuestionKind::Choice),
            "date" => Some(QuestionKind::Date),
            _ => None,
        }
    }

    pub fn allowed() -> &'static str {
        "choice, date"
    }
}

/// The window a date question accepts answers from, both ends included.
///
/// Required on every date question rather than optional. An unbounded date
/// question collects answers scattered across years, the result is a bar per
/// stray date, and nobody can read it -- the same reason options are capped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateCap {
    earliest: NaiveDate,
    latest: NaiveDate,
}

impl DateCap {
    /// Checks the window makes sense, returning why when it does not.
    ///
    /// The past is allowed: "when did you first join?" is a fair question,
    /// and it would be presumptuous to refuse it.
    pub fn new(earliest: NaiveDate, latest: NaiveDate) -> Result<Self, String> {
        if latest < earliest {
            return Err("the latest date is before the earliest".to_string());
        }
        let cap = DateCap { earliest, latest };
        if cap.days() > MAX_DATE_SPAN_DAYS {
            return Err(format!(
                "the date range can span at most {MAX_DATE_SPAN_DAYS} days"
            ));
        }
        Ok(cap)
    }

    pub fn earliest(&self) -> NaiveDate {
        self.earliest
    }

    pub fn latest(&self) -> NaiveDate {
        self.latest
    }

    /// How many days the window holds, counting both ends.
    pub fn days(&self) -> i64 {
        (self.latest - self.earliest).num_days() + 1
    }

    pub fn contains(&self, date: NaiveDate) -> bool {
        self.earliest <= date && date <= self.latest
    }
}

/// Reads a calendar date as `YYYY-MM-DD` and nothing else.
///
/// A date has no time zone, which is the point: "the 5th" must mean the 5th
/// to every voter, wherever they are. Anything carrying a time, or written
/// loosely (`2026-1-5`), is refused rather than guessed at.
pub fn parse_date(raw: &str) -> Option<NaiveDate> {
    let raw = raw.trim();
    if raw.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
}

/// The spelling a date goes back out in. The inverse of [`parse_date`].
pub fn format_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

/// How long a poll stays open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duration {
    OneDay,
    ThreeDays,
    SevenDays,
    /// Open until somebody ends it by hand.
    Permanent,
}

impl Duration {
    /// The spelling stored in `polls.duration`.
    ///
    /// Changing one of these strings orphans every poll already written with
    /// the old one, which is why a test pins them.
    pub fn as_str(&self) -> &'static str {
        match self {
            Duration::OneDay => "1d",
            Duration::ThreeDays => "3d",
            Duration::SevenDays => "7d",
            Duration::Permanent => "permanent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1d" => Some(Duration::OneDay),
            "3d" => Some(Duration::ThreeDays),
            "7d" => Some(Duration::SevenDays),
            "permanent" => Some(Duration::Permanent),
            _ => None,
        }
    }

    /// Every value the API accepts, for the error message when it does not.
    pub fn allowed() -> &'static str {
        "1d, 3d, 7d, permanent"
    }

    /// When a poll opened at `from` stops accepting votes.
    ///
    /// `None` for a permanent poll -- it has no closing time, which is a
    /// different thing from having one in the past.
    pub fn closes_at(&self, from: NaiveDateTime) -> Option<NaiveDateTime> {
        let days = match self {
            Duration::OneDay => 1,
            Duration::ThreeDays => 3,
            Duration::SevenDays => 7,
            Duration::Permanent => return None,
        };
        Some(from + chrono::Duration::days(days))
    }

    /// Wording for the panel, so "3d" is never shown to a person.
    pub fn label(&self) -> &'static str {
        match self {
            Duration::OneDay => "1 day",
            Duration::ThreeDays => "3 days",
            Duration::SevenDays => "7 days",
            Duration::Permanent => "Permanent",
        }
    }
}

/// A group of accounts a poll is open to.
///
/// These mirror the boolean flags on `users`; there is no rank table, and no
/// link between an account and a Minecraft rank, so these are what "who can
/// vote" can currently mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Everyone,
    Admins,
    Members,
    Ogs,
}

impl Audience {
    /// The spelling stored in `poll_audience.audience`. Pinned by a test for
    /// the same reason as [`Duration::as_str`].
    pub fn as_str(&self) -> &'static str {
        match self {
            Audience::Everyone => "everyone",
            Audience::Admins => "admins",
            Audience::Members => "members",
            Audience::Ogs => "ogs",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "everyone" => Some(Audience::Everyone),
            "admins" => Some(Audience::Admins),
            "members" => Some(Audience::Members),
            "ogs" => Some(Audience::Ogs),
            _ => None,
        }
    }

    pub fn allowed() -> &'static str {
        "everyone, admins, members, ogs"
    }

    /// Wording for the panel.
    pub fn label(&self) -> &'static str {
        match self {
            Audience::Everyone => "Everyone",
            Audience::Admins => "Admins",
            Audience::Members => "Members",
            Audience::Ogs => "OGs",
        }
    }
}

/// The account flags an eligibility decision is made from.
///
/// Read from the database rather than the session token: `is_member` is not a
/// JWT claim at all, and the token's expiry is not validated, so nothing it
/// says about privilege can be trusted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    /// Holds the built-in admin role. The "admins" audience means exactly the
    /// accounts that used to have `is_admin` set; other staff roles are not
    /// included.
    pub is_admin: bool,
    pub is_member: bool,
    pub is_og: bool,
}

/// Whether these flags satisfy any one of `audiences`.
///
/// Union, not intersection: a poll open to Admins and OGs means either
/// qualifies, not that you must be both. An empty audience list matches nobody
/// -- a poll nobody may answer is a mistake worth surfacing rather than
/// quietly reading as "everyone".
pub fn in_audience(audiences: &[Audience], flags: Flags) -> bool {
    audiences.iter().any(|a| match a {
        Audience::Everyone => true,
        Audience::Admins => flags.is_admin,
        Audience::Members => flags.is_member,
        Audience::Ogs => flags.is_og,
    })
}

/// Share of *voters* who picked an option, 0-100, rounded to one decimal.
///
/// The denominator is distinct voters rather than vote rows, for both kinds of
/// poll. On a single-answer poll the two are the same number and the bars sum
/// to 100. On a multi-answer poll they are not, and the bars can sum past 100
/// -- which is correct, because "62% of voters wanted this" is the reading that
/// stays true either way, and it is the one Discord shows.
///
/// No voters yields 0.0, not a NaN that would reach the panel as "NaN%".
pub fn percent(option_votes: i64, voters: i64) -> f64 {
    if voters <= 0 || option_votes <= 0 {
        return 0.0;
    }
    let pct = (option_votes as f64) * 100.0 / (voters as f64);
    (pct * 10.0).round() / 10.0
}

/// Whether a poll is still accepting votes, given the two columns that decide
/// it and the current time.
///
/// Mirrors the SQL in `routes::polls`; kept here so the rule exists once in a
/// form that can be tested without a database.
pub fn is_live(
    ended_at: Option<NaiveDateTime>,
    closes_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> bool {
    if ended_at.is_some() {
        return false;
    }
    match closes_at {
        None => true,
        Some(at) => at > now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    /// These strings are in the database. Renaming one does not migrate the
    /// rows already holding the old spelling -- it splits them off silently,
    /// and a poll created last week stops parsing.
    #[test]
    fn stored_spellings_are_fixed() {
        assert_eq!(Duration::OneDay.as_str(), "1d");
        assert_eq!(Duration::ThreeDays.as_str(), "3d");
        assert_eq!(Duration::SevenDays.as_str(), "7d");
        assert_eq!(Duration::Permanent.as_str(), "permanent");

        assert_eq!(Audience::Everyone.as_str(), "everyone");
        assert_eq!(Audience::Admins.as_str(), "admins");
        assert_eq!(Audience::Members.as_str(), "members");
        assert_eq!(Audience::Ogs.as_str(), "ogs");
    }

    #[test]
    fn every_stored_spelling_parses_back() {
        for d in [
            Duration::OneDay,
            Duration::ThreeDays,
            Duration::SevenDays,
            Duration::Permanent,
        ] {
            assert_eq!(Duration::parse(d.as_str()), Some(d));
        }
        for a in [
            Audience::Everyone,
            Audience::Admins,
            Audience::Members,
            Audience::Ogs,
        ] {
            assert_eq!(Audience::parse(a.as_str()), Some(a));
        }
    }

    #[test]
    fn unknown_spellings_are_rejected_rather_than_defaulted() {
        assert_eq!(Duration::parse("14d"), None);
        assert_eq!(Duration::parse(""), None);
        assert_eq!(Duration::parse("1D"), None, "parsing is exact, not lenient");
        assert_eq!(Audience::parse("staff"), None);
        assert_eq!(Audience::parse("Everyone"), None);
    }

    #[test]
    fn a_duration_closes_that_many_days_later() {
        let opened = at("2026-08-24 12:00:00");

        assert_eq!(
            Duration::OneDay.closes_at(opened),
            Some(at("2026-08-25 12:00:00"))
        );
        assert_eq!(
            Duration::ThreeDays.closes_at(opened),
            Some(at("2026-08-27 12:00:00"))
        );
        assert_eq!(
            Duration::SevenDays.closes_at(opened),
            Some(at("2026-08-31 12:00:00"))
        );
    }

    /// Not "closes at some far-off date" -- genuinely no closing time, so the
    /// clock can never end it and only a person can.
    #[test]
    fn a_permanent_poll_has_no_closing_time() {
        assert_eq!(Duration::Permanent.closes_at(at("2026-08-24 12:00:00")), None);
    }

    #[test]
    fn everyone_matches_an_account_with_no_flags_at_all() {
        assert!(in_audience(&[Audience::Everyone], Flags::default()));
    }

    /// Ticking two boxes means either qualifies. Reading it as "both" would
    /// exclude nearly everyone the admin meant to include.
    #[test]
    fn several_audiences_are_a_union_not_an_intersection() {
        let audiences = [Audience::Admins, Audience::Ogs];

        let og_only = Flags { is_og: true, ..Flags::default() };
        let admin_only = Flags { is_admin: true, ..Flags::default() };
        let both = Flags { is_admin: true, is_og: true, ..Flags::default() };

        assert!(in_audience(&audiences, og_only));
        assert!(in_audience(&audiences, admin_only));
        assert!(in_audience(&audiences, both));
    }

    #[test]
    fn an_account_matching_no_audience_is_not_eligible() {
        let members_only = [Audience::Members];
        let og_not_member = Flags { is_og: true, ..Flags::default() };

        assert!(!in_audience(&members_only, og_not_member));
        assert!(!in_audience(&members_only, Flags::default()));
    }

    /// A poll open to nobody is a mistake the admin should see, not something
    /// to reinterpret as "everyone" on their behalf.
    #[test]
    fn no_audiences_matches_nobody_including_an_admin() {
        let admin = Flags { is_admin: true, is_member: true, is_og: true };

        assert!(!in_audience(&[], admin));
    }

    /// The bar has to render before anyone has voted, and 0/0 is where a
    /// percentage turns into NaN.
    #[test]
    fn percentages_are_zero_before_anyone_votes() {
        assert_eq!(percent(0, 0), 0.0);
        assert_eq!(percent(0, 12), 0.0);
    }

    #[test]
    fn a_single_answer_poll_sums_to_one_hundred() {
        // 31 + 14 + 5 == 50 voters.
        let bars = [percent(31, 50), percent(14, 50), percent(5, 50)];

        assert_eq!(bars, [62.0, 28.0, 10.0]);
        assert_eq!(bars.iter().sum::<f64>(), 100.0);
    }

    /// Voters, not votes, is the denominator -- so on a multi-answer poll the
    /// bars can and should sum past 100. Each one still reads correctly on its
    /// own: 75% of voters picked this.
    #[test]
    fn a_multi_answer_poll_may_sum_past_one_hundred() {
        let voters = 4;
        let bars = [percent(3, voters), percent(3, voters), percent(2, voters)];

        assert_eq!(bars, [75.0, 75.0, 50.0]);
        assert!(bars.iter().sum::<f64>() > 100.0);
    }

    #[test]
    fn percentages_carry_one_decimal() {
        assert_eq!(percent(1, 3), 33.3);
        assert_eq!(percent(2, 3), 66.7);
        assert_eq!(percent(1, 7), 14.3);
    }

    /// The one-voter case, which no storage scheme can hide: the result simply
    /// is that person's answer. Worth a test only so nobody later mistakes it
    /// for a bug and "fixes" it into something misleading.
    #[test]
    fn one_voter_reads_as_one_hundred_percent() {
        assert_eq!(percent(1, 1), 100.0);
    }

    #[test]
    fn a_poll_is_live_until_its_closing_time_passes() {
        let now = at("2026-08-24 12:00:00");

        assert!(is_live(None, Some(at("2026-08-24 12:00:01")), now));
        assert!(!is_live(None, Some(at("2026-08-24 11:59:59")), now));
    }

    #[test]
    fn a_closing_time_exactly_now_has_passed() {
        let now = at("2026-08-24 12:00:00");

        assert!(
            !is_live(None, Some(now), now),
            "a poll that closes at noon is not open at noon"
        );
    }

    #[test]
    fn a_permanent_poll_stays_live_until_ended_by_hand() {
        let now = at("2030-01-01 00:00:00");

        assert!(is_live(None, None, now));
        assert!(!is_live(Some(at("2026-08-24 12:00:00")), None, now));
    }

    // ------------------------------------------------------------- forms

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn form_spellings_are_fixed() {
        assert_eq!(Kind::Poll.as_str(), "poll");
        assert_eq!(Kind::Form.as_str(), "form");
        assert_eq!(QuestionKind::Choice.as_str(), "choice");
        assert_eq!(QuestionKind::Date.as_str(), "date");

        for k in [Kind::Poll, Kind::Form] {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        for q in [QuestionKind::Choice, QuestionKind::Date] {
            assert_eq!(QuestionKind::parse(q.as_str()), Some(q));
        }
        assert_eq!(Kind::parse("Form"), None, "parsing is exact, not lenient");
        assert_eq!(QuestionKind::parse("text"), None);
    }

    #[test]
    fn a_date_cap_includes_both_ends() {
        let cap = DateCap::new(day("2026-12-01"), day("2026-12-31")).unwrap();

        assert_eq!(cap.days(), 31);
        assert!(cap.contains(day("2026-12-01")), "the earliest day is allowed");
        assert!(cap.contains(day("2026-12-31")), "and so is the latest");
        assert!(!cap.contains(day("2026-11-30")));
        assert!(!cap.contains(day("2027-01-01")));
    }

    #[test]
    fn a_single_day_window_is_a_valid_cap() {
        let cap = DateCap::new(day("2026-12-05"), day("2026-12-05")).unwrap();
        assert_eq!(cap.days(), 1);
        assert!(cap.contains(day("2026-12-05")));
    }

    #[test]
    fn a_window_that_ends_before_it_starts_is_refused() {
        assert!(DateCap::new(day("2026-12-31"), day("2026-12-01")).is_err());
    }

    /// The span is inclusive, so a whole leap year is exactly the limit and a
    /// day more is past it.
    #[test]
    fn a_window_may_span_a_leap_year_and_no_more() {
        assert!(DateCap::new(day("2028-01-01"), day("2028-12-31")).is_ok());
        assert!(DateCap::new(day("2028-01-01"), day("2029-01-01")).is_err(), "367 days");
    }

    #[test]
    fn dates_are_read_strictly() {
        assert_eq!(parse_date("2026-12-05"), Some(day("2026-12-05")));
        assert_eq!(parse_date(" 2026-12-05 "), Some(day("2026-12-05")), "whitespace is trimmed");

        assert_eq!(parse_date("2026-12-5"), None, "loose spellings are refused");
        assert_eq!(parse_date("2026-02-30"), None, "an impossible date is refused");
        assert_eq!(parse_date("2026-12-05T10:00:00Z"), None, "a date carries no time");
        assert_eq!(parse_date("05/12/2026"), None);
        assert_eq!(parse_date(""), None);
    }

    #[test]
    fn a_date_goes_out_the_way_it_came_in() {
        assert_eq!(format_date(day("2026-01-05")), "2026-01-05");
        assert_eq!(parse_date(&format_date(day("2026-01-05"))), Some(day("2026-01-05")));
    }

    /// Ending early has to beat the clock, or the button would do nothing to a
    /// poll that still had days left.
    #[test]
    fn ending_early_closes_a_poll_that_had_time_left() {
        let now = at("2026-08-24 12:00:00");
        let ended = at("2026-08-24 11:00:00");
        let far_off = at("2026-12-31 00:00:00");

        assert!(is_live(None, Some(far_off), now));
        assert!(!is_live(Some(ended), Some(far_off), now));
    }
}
