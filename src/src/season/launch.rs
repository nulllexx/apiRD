//! Starting the next season later than the last one ended.
//!
//! "End season" normally finishes by starting the server on the new world. It
//! can instead leave the server stopped, with the new world set up and
//! waiting, and start it at a set time (a launch event) or when someone
//! presses Start in the panel. That wait is written to
//! [`AppConfig::season_launch_path`](crate::config::AppConfig) so it survives
//! the API restarting, and while the file exists:
//!
//! - every power action is refused, including a player's "start the server",
//!   so the new season cannot begin early by accident;
//! - [`run_scheduler`] starts the server once the time comes;
//! - another season cannot be ended.
//!
//! The file is removed once the server has been started. A failed scheduled
//! start leaves it in place without a time, so nothing retries in a loop and
//! the panel shows the error with a Start button.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::end;
use super::reset;
use crate::console::audit::{self, Kind, Outcome};
use crate::console::control::{self, PowerAction, ServerState};
use crate::AppState;

/// How far ahead a start can be set.
pub const MAX_AHEAD_DAYS: i64 = 90;
/// How often the scheduler looks at the file.
const TICK: std::time::Duration = std::time::Duration::from_secs(15);

/// A new season set up and waiting for the server to be started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    /// The season that starts.
    pub season: u32,
    pub theme: String,
    /// The season that was ended to make way for it.
    pub ended_season: u32,
    /// When the server is started. `None` waits for someone to start it.
    pub start_at: Option<DateTime<Utc>>,
    /// Who set the current time (or cleared it).
    pub scheduled_by: String,
    pub scheduled_at: DateTime<Utc>,
    /// Why the last attempt to start failed, if it did.
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Check a start time: in the future, and not absurdly far.
pub fn check_start_at(at: DateTime<Utc>, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if at <= now {
        return Err("The start time has to be in the future".to_string());
    }
    if at > now + Duration::days(MAX_AHEAD_DAYS) {
        return Err(format!("The start time can be at most {MAX_AHEAD_DAYS} days away"));
    }
    Ok(at)
}

fn parse(bytes: &[u8]) -> Result<Launch, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("the new season's start file can't be read ({e})"))
}

/// The waiting season, if there is one. Unreadable is an error, not "none":
/// treating a damaged file as absent would let the server be started early.
pub fn read_blocking(path: &str) -> Result<Option<Launch>, String> {
    match std::fs::read(path) {
        Ok(bytes) => parse(&bytes).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the new season's start file can't be read ({e})")),
    }
}

/// [`read_blocking`], without blocking.
pub async fn read(path: &str) -> Result<Option<Launch>, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => parse(&bytes).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the new season's start file can't be read ({e})")),
    }
}

pub async fn write(path: &str, launch: &Launch) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(launch).map_err(io::Error::other)?;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        reset::replace_file(path, &bytes, 0o644)
    })
    .await
    .map_err(io::Error::other)?
}

async fn clear(path: &str) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Why a power action must wait, if a season is waiting to start.
pub async fn power_refusal(path: &str) -> Option<String> {
    match read(path).await {
        Ok(None) => None,
        Ok(Some(l)) => Some(format!(
            "Season {} hasn't started yet{}. Start it from Minecraft Server → Archives.",
            l.season,
            l.start_at.map(|t| format!(" (it is set to start at {})", t.format("%Y-%m-%d %H:%M UTC"))).unwrap_or_default()
        )),
        Err(e) => Some(format!("A new season may be waiting to start: {e}. Start it from Minecraft Server → Archives.")),
    }
}

/// Serializes starts: the scheduler and the Start button can't both start
/// the server.
fn starting_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

static STARTING: AtomicBool = AtomicBool::new(false);

/// Whether a start is under way right now.
pub fn is_starting() -> bool {
    STARTING.load(Ordering::SeqCst)
}

struct StartingFlag;
impl StartingFlag {
    fn raise() -> Self {
        STARTING.store(true, Ordering::SeqCst);
        StartingFlag
    }
}
impl Drop for StartingFlag {
    fn drop(&mut self) {
        STARTING.store(false, Ordering::SeqCst);
    }
}

/// Who asked for a start.
#[derive(Debug, Clone)]
pub enum Trigger {
    /// The time came. Recorded as the person who set it.
    Schedule,
    /// Someone pressed Start.
    Person(String),
}

/// Start the waiting season now. Errors say what to do next and are also
/// kept in the file, so the panel shows them after a scheduled start.
pub async fn start(state: &AppState, trigger: Trigger) -> Result<(), String> {
    let _one = starting_lock().lock().await;
    let path = state.config.season_launch_path.clone();
    let launch = match read(&path).await {
        Ok(Some(l)) => Some(l),
        Ok(None) => return Err("No season is waiting to start".to_string()),
        // Damaged: starting the server and removing the file is still right.
        Err(e) if matches!(trigger, Trigger::Person(_)) => {
            log::warn!("season: starting despite an unreadable start file: {e}");
            None
        }
        Err(e) => return Err(e),
    };
    if end::is_running() {
        return Err("A season is being ended".to_string());
    }
    if let (Trigger::Schedule, Some(l)) = (&trigger, &launch) {
        // Rescheduled or cleared while waiting for the lock.
        if l.start_at.map_or(true, |t| t > Utc::now()) {
            return Ok(());
        }
    }

    let season = launch.as_ref().map(|l| l.season);
    let label = season.map(|s| format!("season {s}")).unwrap_or_else(|| "the new season".into());
    match control::status(&state.config.control_dir).await {
        ServerState::Stopped => {}
        ServerState::Running => {
            // Started some other way (from the host). The season has begun.
            clear(&path).await.map_err(|e| format!("The server is already running, but the start file couldn't be removed ({e})"))?;
            log::warn!("season: {label} was already running; its start is no longer waiting");
            return Ok(());
        }
        ServerState::Unknown => {
            // Usually the sidecar restarting. The scheduler tries again on
            // its next tick; a person is told.
            return Err("Server control isn't reporting the server's state, so it can't be started safely. Try again shortly.".into());
        }
    }

    let (by, command) = match &trigger {
        Trigger::Person(name) => (name.clone(), format!("start {label}")),
        Trigger::Schedule => (
            launch.as_ref().map(|l| l.scheduled_by.clone()).unwrap_or_default(),
            format!("start {label} (scheduled)"),
        ),
    };
    let record = audit::begin(&state.pool, &by, Kind::Season, &command, None).await.map_err(|e| {
        log::error!("season: refusing to start {label} unrecorded: {e}");
        "The server was not started: it could not be recorded in the audit log".to_string()
    })?;

    let _flag = StartingFlag::raise();
    log::info!("season: starting {label} ({command} by {by})");
    let result = end::power(state, PowerAction::Start, end::START_TIMEOUT).await;
    let outcome = match &result {
        Ok(()) => match clear(&path).await {
            Ok(()) => Ok(()),
            // Started all the same; the scheduler finds it running and
            // removes the file then.
            Err(e) => {
                log::error!("season: {label} started, but {path} couldn't be removed: {e}");
                Ok(())
            }
        },
        Err(e) => {
            let why = format!("The server couldn't be started ({e})");
            if let Some(mut l) = launch {
                // No time: a failure is not retried behind anyone's back.
                l.start_at = None;
                l.last_error = Some(why.clone());
                if let Err(w) = write(&path, &l).await {
                    log::error!("season: couldn't record the failed start: {w}");
                }
            }
            Err(why)
        }
    };
    let (o, detail) = match &outcome {
        Ok(()) => (Outcome::Ok, None),
        Err(e) => (Outcome::Failed, Some(e.as_str())),
    };
    audit::finish(&state.pool, &state.console.audit, record, o, detail).await;
    outcome
}

/// Change when the waiting season starts. `None` waits for someone to start
/// it.
pub async fn reschedule(state: &AppState, at: Option<DateTime<Utc>>, by: &str) -> Result<Launch, String> {
    let _one = starting_lock().lock().await;
    let path = &state.config.season_launch_path;
    let mut launch = read(path).await?.ok_or_else(|| "No season is waiting to start".to_string())?;
    if let Some(at) = at {
        check_start_at(at, Utc::now())?;
    }
    launch.start_at = at;
    launch.scheduled_by = by.to_string();
    launch.scheduled_at = Utc::now();
    launch.last_error = None;
    write(path, &launch).await.map_err(|e| format!("The new time couldn't be saved ({e})"))?;
    Ok(launch)
}

/// Start the waiting season when its time comes. Runs for the life of the
/// process.
pub async fn run_scheduler(state: AppState) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let due = match read(&state.config.season_launch_path).await {
            Ok(Some(l)) => l.start_at.is_some_and(|t| t <= Utc::now()),
            Ok(None) => false,
            Err(e) => {
                log::warn!("season: {e}");
                false
            }
        };
        if due && !end::is_running() {
            if let Err(e) = start(&state, Trigger::Schedule).await {
                log::error!("season: scheduled start failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_times_are_in_the_future_and_not_too_far() {
        let now = Utc::now();
        assert!(check_start_at(now + Duration::hours(2), now).is_ok());
        assert!(check_start_at(now, now).is_err());
        assert!(check_start_at(now - Duration::minutes(1), now).is_err());
        assert!(check_start_at(now + Duration::days(MAX_AHEAD_DAYS + 1), now).is_err());
    }

    #[test]
    fn a_missing_file_is_nothing_waiting_and_a_damaged_one_is_an_error() {
        let dir = std::env::temp_dir().join(format!("apird-launch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("season-launch.json");
        let p = path.to_string_lossy().into_owned();
        assert_eq!(read_blocking(&p), Ok(None));
        std::fs::write(&path, b"{not json").unwrap();
        assert!(read_blocking(&p).is_err());
        let launch = Launch {
            season: 13,
            theme: "Glacier".into(),
            ended_season: 12,
            start_at: Some(Utc::now()),
            scheduled_by: "bako".into(),
            scheduled_at: Utc::now(),
            last_error: None,
        };
        std::fs::write(&path, serde_json::to_vec(&launch).unwrap()).unwrap();
        assert_eq!(read_blocking(&p), Ok(Some(launch)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
