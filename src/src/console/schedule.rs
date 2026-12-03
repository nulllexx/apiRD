//! The daily restart schedule.
//!
//! The API restarts the server itself, at set times of day in a set time
//! zone, through the same path as the panel's Restart button
//! (`routes::console::queue_power_action`). That is what makes a queued
//! season end (see `season::pending`) happen at the next scheduled restart:
//! a restart that went around the API -- a plugin stopping the server and
//! Docker bringing it back -- would come back up on the old world.
//!
//! Players are warned in chat before each restart. A restart is skipped if
//! the server isn't running (someone stopped it on purpose) or a season is
//! being ended. A time missed while the API was down is not made up later.

use std::io;
use std::path::Path;

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

/// Most restart times a day.
pub const MAX_TIMES: usize = 12;
/// How often the scheduler looks at the clock. Short enough for the last
/// warning to land close to its time.
const TICK: std::time::Duration = std::time::Duration::from_secs(5);
/// How long before a restart each warning goes out.
pub const WARNINGS: &[(i64, &str)] = &[(15 * 60, "15 minutes"), (5 * 60, "5 minutes"), (60, "1 minute"), (10, "10 seconds")];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub enabled: bool,
    /// Times of day, `HH:MM`, in `timezone`.
    pub times: Vec<String>,
    /// An IANA zone, e.g. `Europe/Bucharest`, so a restart stays at the same
    /// local time across daylight saving changes.
    pub timezone: String,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule { enabled: false, times: Vec::new(), timezone: "UTC".to_string() }
    }
}

impl Schedule {
    /// Checked and tidied: valid zone, valid times, sorted, no repeats.
    pub fn validate(mut self) -> Result<Schedule, String> {
        self.timezone = self.timezone.trim().to_string();
        self.timezone
            .parse::<Tz>()
            .map_err(|_| format!("`{}` isn't a time zone (use a name like Europe/Bucharest)", self.timezone))?;
        let mut times = Vec::new();
        for t in &self.times {
            let parsed = NaiveTime::parse_from_str(t.trim(), "%H:%M")
                .map_err(|_| format!("`{}` isn't a time of day (use HH:MM, e.g. 04:00)", t.trim()))?;
            times.push(parsed);
        }
        times.sort();
        times.dedup();
        if times.len() > MAX_TIMES {
            return Err(format!("At most {MAX_TIMES} restarts a day"));
        }
        if self.enabled && times.is_empty() {
            return Err("Add at least one time to restart at".to_string());
        }
        self.times = times.iter().map(|t| t.format("%H:%M").to_string()).collect();
        Ok(self)
    }

    /// The first restart strictly after `after`, if the schedule is on.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if !self.enabled {
            return None;
        }
        let tz: Tz = self.timezone.parse().ok()?;
        let today = after.with_timezone(&tz).date_naive();
        let times: Vec<NaiveTime> =
            self.times.iter().filter_map(|t| NaiveTime::parse_from_str(t, "%H:%M").ok()).collect();
        (-1..=2)
            .flat_map(|offset| {
                let day = today + Duration::days(offset);
                times.iter().filter_map(move |t| {
                    let local = day.and_time(*t);
                    // A time that doesn't exist that day (clocks going
                    // forward) happens an hour later; one that happens twice
                    // happens the first time.
                    tz.from_local_datetime(&local)
                        .earliest()
                        .or_else(|| tz.from_local_datetime(&(local + Duration::hours(1))).earliest())
                        .map(|d| d.with_timezone(&Utc))
                })
            })
            .filter(|d| *d > after)
            .min()
    }
}

/// The schedule on disk; off if there is none.
pub async fn read(path: &str) -> Result<Schedule, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("the restart schedule can't be read ({e})")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Schedule::default()),
        Err(e) => Err(format!("the restart schedule can't be read ({e})")),
    }
}

pub async fn write(path: &str, schedule: &Schedule) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(schedule).map_err(io::Error::other)?;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::season::reset::replace_file(path, &bytes, 0o644)
    })
    .await
    .map_err(io::Error::other)?
}

/// What happens between `last` and `now` (both exclusive-inclusive): the
/// warnings due, and whether the restart itself is.
pub fn due(schedule: &Schedule, last: DateTime<Utc>, now: DateTime<Utc>) -> (Vec<&'static str>, bool) {
    let Some(next) = schedule.next_after(last) else { return (Vec::new(), false) };
    let warnings = WARNINGS
        .iter()
        .filter(|(lead, _)| {
            let at = next - Duration::seconds(*lead);
            at > last && at <= now
        })
        .map(|(_, label)| *label)
        .collect();
    (warnings, next <= now)
}

/// The chat line for a warning.
/// `update` is the Arclight version a queued software update installs, and
/// `mods` says staged mods and plugins are queued to be applied. A queued
/// season end goes first, then the update, so only the first is mentioned.
pub fn warning_text(label: &str, season_end: Option<(u32, u32)>, update: Option<&str>, mods: bool) -> String {
    match (season_end, update) {
        (Some((ending, next)), _) => {
            format!("say Season {ending} ends in {label}! The server restarts into season {next} on a new world.")
        }
        (None, Some(_)) => format!("say The server restarts in {label} to update its software."),
        (None, None) if mods => format!("say The server restarts in {label} to update its mods and plugins."),
        (None, None) => format!("say The server restarts in {label}."),
    }
}

/// Run the schedule for the life of the process.
pub async fn run(state: crate::AppState) {
    let state = actix_web::web::Data::new(state);
    let mut last = Utc::now();
    let mut complained = false;
    loop {
        tokio::time::sleep(TICK).await;
        let now = Utc::now();
        let schedule = match read(&state.config.restart_schedule_path).await {
            Ok(s) => {
                complained = false;
                s
            }
            Err(e) => {
                if !complained {
                    log::error!("restart schedule: {e}; no scheduled restarts until it is fixed");
                    complained = true;
                }
                last = now;
                continue;
            }
        };
        let (warnings, restart) = due(&schedule, last, now);
        last = now;
        if warnings.is_empty() && !restart {
            continue;
        }
        // An early archive takes a few minutes and leaves the server up; the
        // restart -- likely the one that ends that season -- waits for it
        // rather than being skipped.
        if restart && crate::season::end::archive_running() {
            log::info!("restart schedule: waiting for the world archive to finish before restarting");
            let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(60 * 60);
            while crate::season::end::archive_running() && tokio::time::Instant::now() < give_up {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
        if crate::season::end::is_running() || crate::console::software::is_running() {
            continue;
        }
        let running = crate::console::control::status(&state.config.control_dir).await
            == crate::console::control::ServerState::Running;
        if !running {
            if restart {
                log::info!("restart schedule: the server isn't running, so the scheduled restart was skipped");
            }
            continue;
        }
        let season_end = match crate::season::pending::read(&state.config.season_pending_path).await {
            Ok(Some(p)) => Some((p.request.season, p.request.next_season)),
            _ => None,
        };
        let update = match crate::console::software::read_pending(&state.config).await {
            Ok(Some(p)) => Some(p.version),
            _ => None,
        };
        let mods = crate::season::apply::pending_exists(&state.config);
        // One line, however many warnings this tick covers.
        if let Some(label) = warnings.last() {
            if state.rcon.is_configured() {
                if let Err(e) = state.rcon.execute(&warning_text(label, season_end, update.as_deref(), mods)).await {
                    log::warn!("restart schedule: couldn't warn players: {}", e.user_message());
                }
            }
        }
        if restart {
            log::info!("restart schedule: restarting the server");
            if let Err(e) =
                crate::routes::console::queue_power_action(&state, "restart schedule", crate::console::control::PowerAction::Restart)
                    .await
            {
                log::error!("restart schedule: the restart was refused: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn sched(times: &[&str], tz: &str) -> Schedule {
        Schedule { enabled: true, times: times.iter().map(|t| t.to_string()).collect(), timezone: tz.into() }
            .validate()
            .unwrap()
    }

    #[test]
    fn schedules_are_checked_and_tidied() {
        let s = sched(&["16:00", " 4:00", "04:00"], " Europe/Bucharest ");
        assert_eq!(s.times, ["04:00", "16:00"]);
        assert_eq!(s.timezone, "Europe/Bucharest");
        let bad = |times: &[&str], tz: &str, enabled: bool| {
            Schedule { enabled, times: times.iter().map(|t| t.to_string()).collect(), timezone: tz.into() }.validate()
        };
        assert!(bad(&["25:00"], "UTC", true).is_err());
        assert!(bad(&["04:00"], "Mars/Olympus", true).is_err());
        assert!(bad(&[], "UTC", true).is_err(), "on, but never");
        assert!(bad(&[], "UTC", false).is_ok(), "off needs no times");
    }

    #[test]
    fn the_next_restart_is_in_local_time_across_daylight_saving() {
        let s = sched(&["04:00"], "Europe/Bucharest");
        // Winter: UTC+2.
        assert_eq!(s.next_after(at("2026-12-02T10:00:00Z")), Some(at("2026-12-03T02:00:00Z")));
        // Summer: UTC+3.
        assert_eq!(s.next_after(at("2026-07-01T10:00:00Z")), Some(at("2026-07-02T01:00:00Z")));
        // Earlier the same day.
        assert_eq!(s.next_after(at("2026-12-02T01:00:00Z")), Some(at("2026-12-02T02:00:00Z")));
        // Strictly after.
        assert_eq!(s.next_after(at("2026-12-02T02:00:00Z")), Some(at("2026-12-03T02:00:00Z")));
        let two = sched(&["04:00", "16:00"], "UTC");
        assert_eq!(two.next_after(at("2026-12-02T05:00:00Z")), Some(at("2026-12-02T16:00:00Z")));
        let off = Schedule { enabled: false, ..two };
        assert_eq!(off.next_after(at("2026-12-02T05:00:00Z")), None);
    }

    #[test]
    fn a_time_skipped_by_the_clocks_happens_an_hour_later() {
        // Bucharest goes 03:00 -> 04:00 on 2026-03-29.
        let s = sched(&["03:30"], "Europe/Bucharest");
        assert_eq!(s.next_after(at("2026-03-28T12:00:00Z")), Some(at("2026-03-29T01:30:00Z")));
    }

    #[test]
    fn warnings_and_the_restart_fall_due_once() {
        let s = sched(&["04:00"], "UTC");
        let restart = at("2026-12-03T04:00:00Z");
        assert_eq!(due(&s, restart - Duration::minutes(20), restart - Duration::minutes(16)), (vec![], false));
        assert_eq!(due(&s, restart - Duration::minutes(16), restart - Duration::minutes(15)), (vec!["15 minutes"], false));
        assert_eq!(due(&s, restart - Duration::minutes(15), restart - Duration::minutes(14)), (vec![], false), "not twice");
        assert_eq!(due(&s, restart - Duration::seconds(12), restart - Duration::seconds(7)), (vec!["10 seconds"], false));
        assert_eq!(due(&s, restart - Duration::seconds(2), restart + Duration::seconds(3)), (vec![], true));
        assert_eq!(due(&s, restart + Duration::seconds(3), restart + Duration::seconds(8)), (vec![], false), "only once");
        // A long gap (the API was busy) covers several warnings at once.
        assert_eq!(due(&s, restart - Duration::minutes(6), restart - Duration::seconds(30)), (vec!["5 minutes", "1 minute"], false));
    }

    #[test]
    fn the_warning_says_when_the_season_ends() {
        assert_eq!(warning_text("5 minutes", None, None, false), "say The server restarts in 5 minutes.");
        assert!(warning_text("1 minute", Some((12, 13)), None, true).contains("Season 12 ends in 1 minute"));
        assert_eq!(
            warning_text("15 minutes", None, Some("1.0.2-SNAPSHOT-a3e2991"), true),
            "say The server restarts in 15 minutes to update its software."
        );
        // The season end takes that restart; the update waits for the next.
        assert!(warning_text("1 minute", Some((12, 13)), Some("1.0.2"), false).contains("Season 12 ends"));
        assert_eq!(
            warning_text("5 minutes", None, None, true),
            "say The server restarts in 5 minutes to update its mods and plugins."
        );
    }
}
