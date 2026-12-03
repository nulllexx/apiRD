//! Applying the staged mods and plugins mid-season, and undoing that.
//!
//! The next season's changes (`super::next_mods`) are normally installed by
//! the season end. Applying them instead puts them in now, on the same world
//! and the same season, as one background job:
//!
//! 1. The staged changes are checked: what is installed is what the panel
//!    showed (its staging version), as with the season end.
//! 2. Players are warned, the world saved, and the server stopped.
//! 3. A snapshot of the world is zipped into `WORLD_SNAPSHOT_DIR`, private,
//!    never published; the newest [`KEEP_SNAPSHOTS`] are kept. Removing a
//!    mod deletes its blocks from every chunk that loads without it, and
//!    putting the jar back doesn't bring them back; the snapshot does.
//! 4. The staged changes are installed exactly as the season end would
//!    (jars that go are kept in `.rd-replaced/`, everything undone if a step
//!    fails), the staging area emptied, and what was done recorded, so it
//!    can be undone.
//! 5. The server is started and the job waits, over RCON, for it to answer.
//!    If it doesn't, the job ends with a warning that says how to undo.
//!
//! Undo is the same job the other way round: snapshot, then the jars the
//! apply installed are moved aside (`.rd-replaced/<…>/undone/`) and the ones
//! it moved aside go back. Only the last apply can be undone, and only in
//! the season it was applied in. The world is not rolled back: the snapshot
//! is there for that, by hand.
//!
//! It runs now, or at the next restart like a queued season end or software
//! update (see `routes::mods::apply_queued`). It shares the season job slot
//! (`super::end`), so it never overlaps ending or archiving a season, and
//! power actions wait for it.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::end::{self, Item, Job, Stage};
use super::next_mods::{self, Current, Kind, Staging, Summary};
use crate::config::AppConfig;
use crate::console::control::{self, PowerAction, ServerState};

/// Snapshots kept; the oldest go first.
pub const KEEP_SNAPSHOTS: usize = 3;
/// Free space required beyond the snapshot itself.
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;
/// How often the job asks whether the server is up.
const POLL: Duration = Duration::from_secs(10);

const APPLY: &[Stage] = &[
    ("check", "Checking the staged changes and free space", 2.0),
    ("stop", "Saving the world and stopping the server", 8.0),
    ("zip", "Taking a snapshot of the world", 66.0),
    ("install", "Installing the staged mods and plugins", 4.0),
    ("start", "Starting the server", 4.0),
    ("wait", "Waiting for the server to answer", 16.0),
];
const APPLY_STOPPED: &[Stage] = &[
    ("check", "Checking the staged changes and free space", 2.0),
    ("stop", "Saving the world and stopping the server", 8.0),
    ("zip", "Taking a snapshot of the world", 84.0),
    ("install", "Installing the staged mods and plugins; the server stays stopped", 6.0),
];
const UNDO: &[Stage] = &[
    ("check", "Checking what the last apply changed", 2.0),
    ("stop", "Saving the world and stopping the server", 8.0),
    ("zip", "Taking a snapshot of the world", 66.0),
    ("install", "Putting the previous mods and plugins back", 4.0),
    ("start", "Starting the server", 4.0),
    ("wait", "Waiting for the server to answer", 16.0),
];
const UNDO_STOPPED: &[Stage] = &[
    ("check", "Checking what the last apply changed", 2.0),
    ("stop", "Saving the world and stopping the server", 8.0),
    ("zip", "Taking a snapshot of the world", 84.0),
    ("install", "Putting the previous mods and plugins back; the server stays stopped", 6.0),
];

/// Which way the job goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    Apply,
    Undo,
}

impl What {
    fn kind(self) -> &'static str {
        match self {
            What::Apply => "mods",
            What::Undo => "mods-undo",
        }
    }

    fn word(self) -> &'static str {
        match self {
            What::Apply => "apply",
            What::Undo => "undo",
        }
    }

    fn nothing(self) -> &'static str {
        match self {
            What::Apply => "Nothing was installed.",
            What::Undo => "Nothing was undone.",
        }
    }
}

/// Claim the season job slot, or `None` if a job is running. `start`: the
/// server is started at the end (it was running, or the action is a Restart
/// or Start); otherwise it is left stopped.
pub fn begin(what: What, season: u32, by: &str, start: bool) -> Option<Job> {
    let table = match (what, start) {
        (What::Apply, true) => APPLY,
        (What::Apply, false) => APPLY_STOPPED,
        (What::Undo, true) => UNDO,
        (What::Undo, false) => UNDO_STOPPED,
    };
    end::begin_kind(what.kind(), table, season, by)
}

// ------------------------------------------------------------ files beside the staging area

fn staging_file(cfg: &AppConfig, name: &str) -> PathBuf {
    Path::new(&cfg.mod_staging_dir).join(name)
}

async fn read_json<T: for<'de> Deserialize<'de>>(path: PathBuf, what: &str) -> Result<Option<T>, String> {
    match tokio::fs::read(&path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{what} can't be read ({e})")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{what} can't be read ({e})")),
    }
}

async fn write_json<T: Serialize>(path: PathBuf, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        super::reset::replace_file(&path, &bytes, 0o600)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

async fn remove(path: PathBuf) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// An apply queued for the next restart. While one is, the staging area is
/// frozen, so what it installs is what was reviewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    /// The staging version the panel showed.
    pub version: String,
    pub queued_by: String,
    pub queued_at: DateTime<Utc>,
}

fn pending_path(cfg: &AppConfig) -> PathBuf {
    staging_file(cfg, "apply-pending.json")
}

pub fn pending_exists(cfg: &AppConfig) -> bool {
    fs::symlink_metadata(pending_path(cfg)).is_ok()
}

pub async fn read_pending(cfg: &AppConfig) -> Result<Option<Pending>, String> {
    read_json(pending_path(cfg), "The queued mod apply").await
}

pub async fn write_pending(cfg: &AppConfig, pending: &Pending) -> Result<(), String> {
    write_json(pending_path(cfg), pending).await.map_err(|e| format!("The apply couldn't be queued ({e})"))
}

pub async fn clear_pending(cfg: &AppConfig) -> io::Result<()> {
    remove(pending_path(cfg)).await
}

/// One jar an apply installed or moved aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jar {
    pub kind: Kind,
    pub file: String,
    pub name: String,
    pub version: String,
}

/// What the last apply changed, so it can be undone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Applied {
    pub season: u32,
    pub at: DateTime<Utc>,
    pub by: String,
    /// The folder under the server's `.rd-replaced/` that keeps the jars
    /// that went.
    pub backup: String,
    pub installed: Vec<Jar>,
    pub moved: Vec<Jar>,
    /// The snapshot taken before it.
    pub snapshot: Option<String>,
}

impl Applied {
    fn backup_dir(&self, cfg: &AppConfig) -> Result<PathBuf, String> {
        let plain = !self.backup.is_empty()
            && self.backup.len() <= 255
            && !self.backup.starts_with('.')
            && !self.backup.contains(['/', '\\', '\0']);
        if !plain {
            return Err("The record of the last apply names an odd backup folder; undo it by hand".to_string());
        }
        Ok(Path::new(&cfg.minecraft_server_dir).join(".rd-replaced").join(&self.backup))
    }
}

fn applied_path(cfg: &AppConfig) -> PathBuf {
    staging_file(cfg, "last-apply.json")
}

/// The last apply, if one can still be undone: it was this season's.
pub async fn last_applied(cfg: &AppConfig) -> Result<Option<Applied>, String> {
    let applied: Option<Applied> = read_json(applied_path(cfg), "The record of the last apply").await?;
    let season = end::read_season_info(&cfg.season_info_path).ok().map(|i| i.season);
    Ok(applied.filter(|a| Some(a.season) == season))
}

/// Forget the last apply: once it is undone, or a season end has replaced
/// what it installed.
pub async fn forget_applied(cfg: &AppConfig) -> io::Result<()> {
    remove(applied_path(cfg)).await
}

// ------------------------------------------------------------ snapshots

/// A snapshot, as the panel lists it.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub file: String,
    pub size: u64,
    pub created: String,
}

pub struct Snapshots {
    dir: PathBuf,
}

impl Snapshots {
    pub fn new(cfg: &AppConfig) -> Self {
        Snapshots { dir: PathBuf::from(&cfg.world_snapshot_dir) }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder must not be one the server or the website reads: a
    /// snapshot holds the whole world.
    pub fn check_location(&self, cfg: &AppConfig) -> Result<(), String> {
        let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let inside = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
        for (outside, what) in [
            (&cfg.minecraft_server_dir, "the server directory"),
            (&cfg.mods_dir, "the server's mods folder"),
            (&cfg.plugins_dir, "the server's plugins folder"),
            (&cfg.seasons_path, "the website"),
            (&cfg.archives_dir, "the website"),
            (&cfg.storage_base, "the website"),
            (&cfg.mod_staging_dir, "the staging folder"),
            (&cfg.client_mods_dir, "the client-only mods folder"),
        ] {
            let other = Path::new(outside);
            if inside(&self.dir, other) || inside(&resolve(&self.dir), &resolve(other)) {
                return Err(format!(
                    "WORLD_SNAPSHOT_DIR ({}) is inside {what}; world snapshots must be kept somewhere private",
                    self.dir.display()
                ));
            }
        }
        Ok(())
    }

    /// The snapshots, newest first.
    pub fn list(&self) -> Vec<Snapshot> {
        let mut found: Vec<(SystemTime, Snapshot)> = Vec::new();
        let Ok(entries) = fs::read_dir(&self.dir) else { return Vec::new() };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if !file.starts_with("world-") || !file.ends_with(".zip") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
            if !meta.is_file() {
                continue;
            }
            let at = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let created = DateTime::<Utc>::from(at).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            found.push((at, Snapshot { file, size: meta.len(), created }));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.file.cmp(&a.1.file)));
        found.into_iter().map(|(_, s)| s).collect()
    }

    /// Make sure `needed` bytes fit, removing the oldest snapshots if they
    /// don't (never the last one). Returns the ones removed.
    fn make_room(&self, needed: u64) -> Result<Vec<String>, String> {
        create_private_dir(&self.dir).map_err(|e| format!("The snapshot folder can't be created ({e})"))?;
        // Left by a job that was cut short.
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(".world-") && name.ends_with(".partial") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let mut removed = Vec::new();
        loop {
            let free = fs2::available_space(&self.dir).map_err(|e| format!("The free space can't be read ({e})"))?;
            let wanted = needed.saturating_add(SPACE_MARGIN);
            if free >= wanted {
                return Ok(removed);
            }
            let list = self.list();
            if list.len() <= 1 {
                return Err(format!(
                    "There isn't enough free disk space for the world snapshot: it needs up to {} MiB, and {} MiB are free",
                    wanted / (1024 * 1024),
                    free / (1024 * 1024)
                ));
            }
            let oldest = &list[list.len() - 1].file;
            fs::remove_file(self.dir.join(oldest)).map_err(|e| format!("{oldest} couldn't be removed to make room ({e})"))?;
            removed.push(oldest.clone());
        }
    }

    /// Zip `items` as a new snapshot, check it, and keep the newest
    /// [`KEEP_SNAPSHOTS`]. Returns its name and size.
    fn take(&self, items: Vec<Item>, season: u32, what: What, job: &Job) -> Result<(String, u64), String> {
        // `Season_9/world/…` in a download; `world/…` here.
        let prefix = format!("Season_{season}/");
        let items: Vec<Item> = items
            .into_iter()
            .map(|mut i| {
                if let Some(rest) = i.name.strip_prefix(&prefix) {
                    i.name = rest.to_string();
                }
                i
            })
            .collect();
        let name = format!("world-season-{season}-{}-before-{}.zip", Utc::now().format("%Y%m%d-%H%M%S"), what.word());
        let tmp = self.dir.join(format!(".{name}.partial"));
        let written = (|| {
            let (size, written) = end::write_zip(&items, &tmp, job).map_err(|e| format!("zipping failed: {e}"))?;
            end::verify_zip(&tmp, &written)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
            }
            fs::rename(&tmp, self.dir.join(&name)).map_err(|e| e.to_string())?;
            Ok::<u64, String>(size)
        })();
        let size = written.inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        for old in self.list().iter().skip(KEEP_SNAPSHOTS) {
            let _ = fs::remove_file(self.dir.join(&old.file));
        }
        Ok((name, size))
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

// ------------------------------------------------------------ what to warn about

/// What applying the staged changes mid-season risks, in words: removals,
/// and replacements by an older version.
pub fn warnings(current: &[Current], summary: &Summary) -> Vec<String> {
    let mut out = Vec::new();
    for c in current {
        if c.removed {
            out.push(match c.kind {
                Kind::Mods => format!(
                    "{} is removed: its blocks, items and creatures disappear from every part of the world that loads without it",
                    c.name
                ),
                Kind::Plugins => format!("The plugin {} is removed: its data folder stays, but it stops running", c.name),
            });
            continue;
        }
        let Some(file) = &c.replaced_by else { continue };
        let Some(staged) = summary.uploads.iter().find(|s| s.upload.kind == c.kind && &s.upload.file == file) else {
            continue;
        };
        let (old, new) = (c.version.as_str(), staged.upload.version.as_str());
        if !old.is_empty() && !new.is_empty() && crate::console::software::compare_versions(new, old) == Ordering::Less {
            out.push(format!(
                "{} goes back from {old} to {new}: what a newer version saved may not load in an older one",
                c.name
            ));
        }
    }
    out
}

// ------------------------------------------------------------ the job

/// Carry out an apply or an undo. The outcome is written to the job; the
/// returned error, if any, is the same text. `version`: the staging version
/// to apply (an undo has none).
pub async fn run(
    state: actix_web::web::Data<crate::AppState>,
    job: Job,
    what: What,
    version: Option<String>,
    by: String,
    start: bool,
) -> Result<(), String> {
    let mut stopped_by_us = false;
    let result = steps(&state, &job, what, version.as_deref(), &by, start, &mut stopped_by_us).await;
    let result = match result {
        Err(e) if stopped_by_us => {
            // Nothing changed; the server doesn't stay down because of it.
            end::locked(&job).stage_label = "Starting the server again";
            match end::power(&state, PowerAction::Start, end::START_TIMEOUT).await {
                Ok(()) => Err(format!("{e} The server was started again.")),
                Err(why) => Err(format!("{e} Starting the server again ALSO failed ({why}); start it from the Console.")),
            }
        }
        other => other,
    };
    match &result {
        Ok(()) => log::info!("mods: {by}'s {} finished", what.word()),
        Err(e) => log::error!("mods: {by}'s {} failed: {e}", what.word()),
    }
    end::finish(&job, result.clone().err());
    result
}

async fn steps(
    state: &crate::AppState,
    job: &Job,
    what: What,
    version: Option<&str>,
    by: &str,
    start: bool,
    stopped_by_us: &mut bool,
) -> Result<(), String> {
    let cfg = state.config.clone();
    let nothing = what.nothing();

    end::set_stage(job, "check");
    let plan = {
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || end::plan(&cfg))
            .await
            .map_err(|e| format!("The check failed: {e}"))?
            .map_err(|e| format!("{e}. {nothing}"))?
    };
    let season = end::locked(job).season;
    if plan.season != season {
        return Err(format!("ServerSideUtils now reports season {}, not {season}. {nothing}", plan.season));
    }
    if plan.queued {
        return Err(format!(
            "A season end is queued for the next restart, and it installs the staged mods and plugins itself. {nothing}"
        ));
    }
    let undoing = match what {
        What::Apply => {
            let summary = plan.next_mods.as_ref().ok_or_else(|| {
                format!("The staged mods and plugins can't be read ({}). {nothing}", plan.next_mods_error.as_deref().unwrap_or("unknown error"))
            })?;
            if summary.empty {
                return Err("Nothing is staged, so there is nothing to apply.".to_string());
            }
            if version.is_some_and(|v| v != summary.version) {
                return Err(format!("The staged mods and plugins changed since they were checked. {nothing}"));
            }
            None
        }
        What::Undo => {
            let applied = last_applied(&cfg).await?.ok_or_else(|| "There's no apply this season to undo.".to_string())?;
            Some(applied)
        }
    };
    let snapshots = Snapshots::new(&cfg);
    snapshots.check_location(&cfg).map_err(|e| format!("{e}. {nothing}"))?;
    let removed = {
        let (dir, bytes) = (snapshots.dir().to_path_buf(), plan.bytes);
        tokio::task::spawn_blocking(move || Snapshots { dir }.make_room(bytes))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e}. {nothing}"))?
    };
    for name in removed {
        end::note(job, format!("Removed the oldest snapshot, {name}, to make room"));
    }
    let initial = control::status(&cfg.control_dir).await;
    if initial == ServerState::Unknown {
        return Err(format!(
            "Server control isn't reporting the server's state, so it can't be stopped and started safely. {nothing}"
        ));
    }

    end::set_stage(job, "stop");
    if initial == ServerState::Running {
        stop_server(state, job, what, nothing).await?;
        *stopped_by_us = start;
    } else {
        end::note(job, "The server was already stopped");
    }

    end::set_stage(job, "zip");
    let items = end::walk_again(&cfg, job, plan.season).await.map_err(|e| format!("{e}. {nothing}"))?;
    let (snapshot, size) = {
        let (dir, job) = (snapshots.dir().to_path_buf(), job.clone());
        tokio::task::spawn_blocking(move || Snapshots { dir }.take(items, season, what, &job))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
            .map_err(|e| format!("The world snapshot failed ({e}). {nothing}"))?
    };
    end::note(job, format!(
        "Saved a private snapshot of the world, {snapshot} ({} MiB), in {}",
        size.div_ceil(1024 * 1024),
        snapshots.dir().display()
    ));

    end::set_stage(job, "install");
    match undoing {
        None => install(state, job, version, by, season, snapshot).await?,
        Some(applied) => undo(&cfg, job, &applied).await?,
    }
    // Changed for good from here: a failure no longer starts the old setup.
    *stopped_by_us = false;
    if !start {
        end::note(job, "The server was left stopped; it runs with these mods and plugins from its next start");
        return Ok(());
    }

    end::set_stage(job, "start");
    end::power(state, PowerAction::Start, end::START_TIMEOUT).await.map_err(|e| {
        format!(
            "The mods and plugins are in place, but the server couldn't be started ({e}). Start it from the Console{}.",
            if what == What::Apply { ", or undo the apply" } else { "" }
        )
    })?;

    end::set_stage(job, "wait");
    if !state.rcon.is_configured() {
        end::note(job, "RCON isn't configured, so whether the server came up isn't checked");
        return Ok(());
    }
    let wait = crate::console::software::START_WAIT;
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(POLL).await;
        if state.rcon.execute_within("list", Duration::from_secs(5)).await.is_ok() {
            end::note(job, format!("The server answered after {} s", started.elapsed().as_secs()));
            return Ok(());
        }
        if started.elapsed() >= wait {
            end::locked(job).warning = Some(format!(
                "The server was started, but it hasn't answered in {} minutes. Check the Console for errors{}",
                wait.as_secs() / 60,
                if what == What::Apply {
                    "; if it doesn't come up, undo the apply to put the previous mods and plugins back."
                } else {
                    "."
                }
            ));
            return Ok(());
        }
    }
}

/// Warn players, save, and stop the server.
async fn stop_server(state: &crate::AppState, job: &Job, what: What, nothing: &str) -> Result<(), String> {
    if state.rcon.is_configured() {
        let say = match what {
            What::Apply => "say The server is restarting to update its mods and plugins. Back in a few minutes!",
            What::Undo => "say The server is restarting to undo a mod update. Back in a few minutes!",
        };
        let _ = state.rcon.execute(say).await;
        if let Err(e) = state.rcon.execute_within("save-all flush", crate::rcon::SLOW_COMMAND_TIMEOUT).await {
            end::note(job, format!("The world couldn't be saved before stopping ({}); the shutdown saves it", e.user_message()));
        }
    } else {
        end::note(job, "RCON isn't configured, so players weren't warned; the shutdown saves the world");
    }
    end::power(state, PowerAction::Stop, end::STOP_TIMEOUT)
        .await
        .map_err(|e| format!("The server couldn't be stopped ({e}). {nothing}"))
}

fn jar_of(kind: Kind, file: &str, name: &str, version: &str) -> Jar {
    Jar { kind, file: file.to_string(), name: name.to_string(), version: version.to_string() }
}

/// Install what is staged, record it, and empty the staging area.
async fn install(
    state: &crate::AppState,
    job: &Job,
    version: Option<&str>,
    by: &str,
    season: u32,
    snapshot: String,
) -> Result<(), String> {
    let cfg = state.config.clone();
    let _staging = next_mods::LOCK.lock().await;
    let (wanted, by) = (version.map(str::to_string), by.to_string());
    let done = tokio::task::spawn_blocking(move || -> Result<(Applied, String), String> {
        let staging = Staging::new(&cfg);
        let (current, summary) = staging.overview(&cfg).map_err(|e| e.to_string())?;
        if wanted.is_some_and(|v| v != summary.version) {
            return Err("The staged mods and plugins changed since they were checked".to_string());
        }
        let installed = staging.install(&cfg, season)?.ok_or("Nothing is staged")?;
        let applied = Applied {
            season,
            at: Utc::now(),
            by,
            backup: installed.backup.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            installed: summary.uploads.iter().map(|s| jar_of(s.upload.kind, &s.upload.file, &s.upload.name, &s.upload.version)).collect(),
            moved: current
                .iter()
                .filter(|c| c.removed || c.replaced_by.is_some())
                .map(|c| jar_of(c.kind, &c.file, &c.name, &c.version))
                .collect(),
            snapshot: Some(snapshot),
        };
        Ok((applied, installed.describe(&cfg.minecraft_server_dir)))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
    .map_err(|e| format!("{e}. {}", What::Apply.nothing()))?;
    let (applied, described) = done;
    end::note(job, described);

    let cfg = state.config.clone();
    if let Err(e) = write_json(applied_path(&cfg), &applied).await {
        log::error!("mods: the apply couldn't be recorded: {e}");
        end::note(job, format!(
            "What was applied couldn't be recorded ({e}), so it can't be undone from the panel; the jars that went are in .rd-replaced/{}",
            applied.backup
        ));
    }
    let cleared = {
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || Staging::new(&cfg).clear()).await.map_err(|e| e.to_string()).and_then(|r| r)
    };
    if let Err(e) = cleared {
        end::note(job, format!("The staged jars were installed, but the staging folder couldn't be emptied ({e}); clear it before staging more"));
    }
    Ok(())
}

/// Put back what the last apply changed.
async fn undo(cfg: &AppConfig, job: &Job, applied: &Applied) -> Result<(), String> {
    let nothing = What::Undo.nothing();
    let backup = applied.backup_dir(cfg).map_err(|e| format!("{e}. {nothing}"))?;
    let pairs = |jars: &[Jar]| jars.iter().map(|j| (j.kind, j.file.clone())).collect::<Vec<_>>();
    let (installed, moved) = (pairs(&applied.installed), pairs(&applied.moved));
    let reverted = {
        let (cfg, backup) = (cfg.clone(), backup.clone());
        tokio::task::spawn_blocking(move || next_mods::revert(&cfg, &backup, &installed, &moved))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
            .map_err(|e| format!("{e} {nothing}"))?
    };
    let shown = reverted.backup.strip_prefix(&cfg.minecraft_server_dir).unwrap_or(&reverted.backup).display().to_string();
    end::note(job, format!(
        "Put back {} jar(s); the {} jar(s) the apply installed are kept in {shown}",
        reverted.installed, reverted.moved
    ));
    if let Err(e) = forget_applied(cfg).await {
        end::note(job, format!("The record of the apply couldn't be removed ({e}); don't undo it again"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::season::next_mods::{Staged, Upload};

    fn config(base: &Path, snapshots: &str) -> AppConfig {
        let (b, snapshots) = (base.to_path_buf(), snapshots.to_string());
        AppConfig::build(move |key| {
            let p = |rel: &str| Some(b.join(rel).to_string_lossy().into_owned());
            match key {
                "DB_HOST" | "DB_USER" | "DB_PASSWORD" | "DB_NAME" | "JWT_SECRET" => Some("x".into()),
                "MINECRAFT_SERVER_DIR" => p("server"),
                "MODS_DIR" => p("server/mods"),
                "PLUGINS_DIR" => p("server/plugins"),
                "SEASONS_PATH" => p("web/content"),
                "ARCHIVES_DIR" => p("web/archives"),
                "STORAGE_BASE" => p("web/projects"),
                "MOD_STAGING_DIR" => p("data/next-season-mods"),
                "CLIENT_MODS_DIR" => p("data/client-mods"),
                "WORLD_SNAPSHOT_DIR" => p(&snapshots),
                _ => None,
            }
        })
        .unwrap()
    }

    #[test]
    fn snapshots_are_kept_only_somewhere_private() {
        let base = std::env::temp_dir().join(format!("apird-apply-{}", uuid::Uuid::new_v4()));
        for (dir, ok) in [
            ("data/world-snapshots", true),
            ("server/snapshots", false),
            ("web/content/snapshots", false),
            ("data/next-season-mods/snapshots", false),
            ("data", false),
        ] {
            let cfg = config(&base, dir);
            assert_eq!(Snapshots::new(&cfg).check_location(&cfg).is_ok(), ok, "{dir}");
        }
    }

    #[test]
    fn snapshots_are_listed_newest_first_and_nothing_else_is() {
        let base = std::env::temp_dir().join(format!("apird-apply-{}", uuid::Uuid::new_v4()));
        let cfg = config(&base, "snaps");
        let snapshots = Snapshots::new(&cfg);
        assert!(snapshots.list().is_empty(), "a missing folder is none");
        fs::create_dir_all(base.join("snaps/world-dir.zip")).unwrap();
        for (i, name) in ["world-season-9-a-before-apply.zip", "world-season-9-b-before-undo.zip", "notes.txt", ".world-x.zip.partial"]
            .iter()
            .enumerate()
        {
            let path = base.join("snaps").join(name);
            fs::write(&path, vec![0u8; i + 1]).unwrap();
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + i as u64 * 60);
            fs::File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
        }
        let listed: Vec<String> = snapshots.list().into_iter().map(|s| s.file).collect();
        assert_eq!(listed, ["world-season-9-b-before-undo.zip", "world-season-9-a-before-apply.zip"]);
        // Room enough: nothing is removed, and the leftover partial goes.
        assert!(snapshots.make_room(1).unwrap().is_empty());
        assert!(!base.join("snaps/.world-x.zip.partial").exists());
        // Never room for this: the oldest go, never the last.
        let err = snapshots.make_room(u64::MAX / 2).unwrap_err();
        assert!(err.contains("isn't enough free disk space"), "{err}");
        let listed: Vec<String> = snapshots.list().into_iter().map(|s| s.file).collect();
        assert_eq!(listed, ["world-season-9-b-before-undo.zip"]);
        let _ = fs::remove_dir_all(&base);
    }

    fn current(kind: Kind, file: &str, name: &str, version: &str, removed: bool, replaced_by: Option<&str>) -> Current {
        Current {
            kind,
            file: file.into(),
            name: name.into(),
            version: version.into(),
            size: 1,
            removed,
            replaced_by: replaced_by.map(str::to_string),
        }
    }

    fn staged(kind: Kind, file: &str, version: &str) -> Staged {
        Staged {
            upload: Upload {
                kind,
                file: file.into(),
                size: 1,
                sha256: String::new(),
                name: String::new(),
                version: version.into(),
                ids: Vec::new(),
                plugin: None,
                uploaded_by: "bako".into(),
                uploaded_at: String::new(),
            },
            replaces: Vec::new(),
        }
    }

    #[test]
    fn removals_and_downgrades_are_warned_about() {
        let summary = Summary {
            version: String::new(),
            uploads: vec![
                staged(Kind::Mods, "create-6.0.5.jar", "6.0.5"),
                staged(Kind::Mods, "jei-20.jar", "20.0"),
                staged(Kind::Mods, "odd.jar", ""),
            ],
            removals: Vec::new(),
            leaving: 0,
            empty: false,
            notes: Vec::new(),
        };
        let now = [
            current(Kind::Mods, "create-6.0.6.jar", "Create", "6.0.6", false, Some("create-6.0.5.jar")),
            current(Kind::Mods, "jei-19.jar", "JEI", "19.0", false, Some("jei-20.jar")),
            current(Kind::Mods, "odd-old.jar", "Odd", "2.0", false, Some("odd.jar")),
            current(Kind::Mods, "mekanism.jar", "Mekanism", "10.7", true, None),
            current(Kind::Plugins, "EssentialsX.jar", "Essentials", "2.21", true, None),
            current(Kind::Mods, "spark.jar", "spark", "1.0", false, None),
        ];
        let said = warnings(&now, &summary);
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].starts_with("Create goes back from 6.0.6 to 6.0.5"), "{said:?}");
        assert!(said[1].starts_with("Mekanism is removed: its blocks"), "{said:?}");
        assert!(said[2].starts_with("The plugin Essentials is removed"), "{said:?}");
    }
}
