use std::sync::Arc;
use std::time::Duration;

use actix_web::{web, HttpResponse};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::console::control::{self, Phase, PowerAction};
use crate::console::files::{Download, ServerFiles};
use crate::console::files_write::{MAX_EDIT_BYTES, MAX_UPLOAD_BYTES};
use crate::console::inventory::{self, InventoryError};
use crate::console::multiverse::{self, ContainerKind};
use crate::console::textures::TextureError;
use crate::console::players::{self, PlayerAction};
use crate::console::stats::{self, STATS_MAX_AGE};
use crate::console::audit::{self, Kind, Outcome};
use crate::console::{sse_event, sse_frame, strip_ansi, Line, LogSource};
use crate::error::AppError;
use crate::access::perm;
use crate::middleware::permission::{Principal, Require};
use crate::AppState;

/// Idle gap after which a comment frame is emitted. Keeps intermediaries from
/// reaping a quiet connection, and lets the browser notice a dead socket.
const HEARTBEAT: Duration = Duration::from_secs(15);

fn sse_response() -> actix_web::HttpResponseBuilder {
    let mut builder = HttpResponse::Ok();
    builder
        .content_type("text/event-stream")
        .insert_header(("Cache-Control", "no-cache"))
        .insert_header(("X-Accel-Buffering", "no"));
    builder
}

/// The SSE event name attribution lines are delivered under.
///
/// A `&'static str` chosen here and nowhere else. See `console::audit` for why
/// that is the security property and not just a naming convention.
const AUDIT_EVENT: &str = "audit";

fn log_stream(
    backlog: Vec<Line>,
    rx: broadcast::Receiver<Arc<str>>,
    audit: Option<(Vec<Line>, broadcast::Receiver<Arc<str>>)>,
    heartbeat: Duration,
) -> impl futures_util::Stream<Item = Result<web::Bytes, actix_web::Error>> {
    // The whole replay buffer goes out as one frame so a reconnecting client
    // repaints in a single pass rather than a few hundred. Recent attribution
    // rides along in the same frame, named, so a console opened mid-session
    // starts with the actions it missed rather than only future ones.
    let (audit_backlog, audit_rx) = match audit {
        Some((backlog, rx)) => (backlog, Some(rx)),
        None => (Vec::new(), None),
    };

    // Merged by arrival order, so a reconnecting client sees the interleaving a
    // viewer who never left would have seen: each attribution line next to the
    // log line its command produced, rather than every one of them at the end.
    //
    // Nothing is filtered out by age. The two buffers do cover different spans
    // -- a busy server fills the log in minutes, while the same number of
    // console actions can span days -- but the fix for that is the audit hub's
    // smaller capacity, not dropping entries here. Cutting at the oldest log
    // line looks reasonable and quietly eats the attribution for the command
    // that produced it.
    let mut replay: Vec<(u64, String)> = backlog
        .iter()
        .map(|line| (line.seq, sse_frame(line.as_ref())))
        .chain(
            audit_backlog
                .iter()
                .map(|line| (line.seq, sse_event(AUDIT_EVENT, line.as_ref()))),
        )
        .collect();
    replay.sort_by_key(|(seq, _)| *seq);

    let head = web::Bytes::from(
        replay.into_iter().map(|(_, frame)| frame).collect::<String>(),
    );

    let live = futures_util::stream::unfold(
        (rx, audit_rx),
        move |(mut rx, mut audit_rx)| async move {
            // A closed audit channel must not become a busy loop, so it is
            // dropped from the select rather than polled forever. `pending()`
            // is what lets one select arm be absent.
            let frame = tokio::select! {
                // `timeout` doubles as the heartbeat clock, which avoids pulling
                // in tokio-stream or hand-rolling a select! just for a keepalive.
                result = tokio::time::timeout(heartbeat, rx.recv()) => match result {
                    Ok(Ok(line)) => web::Bytes::from(sse_frame(&line)),
                    // Surfaced rather than swallowed, so a slow client can see
                    // that it missed lines instead of silently believing the log
                    // went quiet.
                    Ok(Err(RecvError::Lagged(n))) => web::Bytes::from(format!(": lagged {n}\n\n")),
                    Ok(Err(RecvError::Closed)) => return None,
                    Err(_elapsed) => web::Bytes::from_static(b": ping\n\n"),
                },
                result = async {
                    match audit_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match result {
                    Ok(line) => web::Bytes::from(sse_event(AUDIT_EVENT, &line)),
                    Err(RecvError::Lagged(n)) => {
                        web::Bytes::from(format!(": audit lagged {n}\n\n"))
                    }
                    // The log stream outlives the audit channel rather than
                    // ending with it: losing attribution is bad, losing the
                    // console as well would be worse.
                    Err(RecvError::Closed) => {
                        audit_rx = None;
                        web::Bytes::from_static(b": audit closed\n\n")
                    }
                },
            };
            Some((Ok::<_, actix_web::Error>(frame), (rx, audit_rx)))
        },
    );

    futures_util::stream::once(async move { Ok::<_, actix_web::Error>(head) }).chain(live)
}

#[derive(Deserialize)]
struct StreamQuery {
    source: Option<String>,
}

/// GET /api/admin/console/stream?source=log|stdout — live log, backlog first.
async fn stream_log(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    query: web::Query<StreamQuery>,
) -> HttpResponse {
    let source = LogSource::parse(query.source.as_deref());
    let (backlog, rx) = state.console.get(source).subscribe();
    // Attribution rides along with whichever log the viewer chose, since it
    // belongs to neither and is relevant to both.
    let audit = state.console.audit.subscribe();
    sse_response().streaming(log_stream(backlog, rx, Some(audit), HEARTBEAT))
}

#[derive(Deserialize)]
struct CommandBody {
    command: String,
}

/// POST /api/admin/console/command — run one command over RCON.
async fn run_command(
    state: web::Data<AppState>,
    admin: Require<perm::ConsoleCommand>,
    body: web::Json<CommandBody>,
) -> Result<HttpResponse, AppError> {
    let command = validate_command(&body.command)?;

    // Who ran what. There is deliberately no denylist — the route is
    // admin-only and operators need the full command set — so attribution is
    // what makes that safe to offer rather than restriction.
    log::info!("console command by {}: {}", admin.username, command);
    let record = audit_or_refuse(&state, &admin, Kind::Command, &command, None).await?;

    let output = audit::settle(
        &state.pool,
        &state.console.audit,
        record,
        run_rcon(&state, &command).await,
    )
    .await?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "command": command,
        "output": strip_ansi(output.trim()),
    })))
}

/// Open an audit record, or refuse the action.
///
/// Every mutating console route goes through here first. The refusal is the
/// point: an action nobody can be shown to have taken is exactly what this
/// exists to prevent, so failing to record one means not doing it. That costs
/// nothing in practice — `Require` is itself resolved by a database query, so
/// a database that cannot be reached has already turned every one of these
/// routes into an error.
pub(crate) async fn audit_or_refuse(
    state: &AppState,
    admin: &Principal,
    kind: Kind,
    command: &str,
    target: Option<&str>,
) -> Result<audit::Record, AppError> {
    audit::begin(&state.pool, &admin.username, kind, command, target)
        .await
        .map_err(|e| {
            log::error!("console: refusing to run `{command}` unrecorded: {e}");
            AppError::Internal(
                "The action was not run: it could not be recorded in the audit log".to_string(),
            )
        })
}

/// Run a command that has already been validated, mapping any failure onto the
/// message an operator should see.
async fn run_rcon(state: &AppState, command: &str) -> Result<String, AppError> {
    state.rcon.execute(command).await.map_err(|e| {
        log::error!("console: RCON command failed: {e}");
        AppError::Internal(e.user_message())
    })
}

/// Reject commands that are empty, oversized, or carry control characters.
///
/// Shape only — the caller is already an authenticated admin, so this guards
/// against mangled input rather than against the operator.
pub fn validate_command(raw: &str) -> Result<String, AppError> {
    let command = raw.trim();

    if command.is_empty() {
        return Err(AppError::BadRequest("Command cannot be empty".to_string()));
    }
    if command.chars().count() > 512 {
        return Err(AppError::BadRequest("Command is too long".to_string()));
    }
    if command.chars().any(char::is_control) {
        return Err(AppError::BadRequest(
            "Command contains control characters".to_string(),
        ));
    }

    // Operators type Minecraft commands with the leading slash out of habit;
    // RCON wants them without.
    Ok(command.trim_start_matches('/').trim().to_string())
}

/// POST /api/admin/console/power/{action} — start, stop or restart.

async fn power(
    state: web::Data<AppState>,
    admin: Require<perm::ConsolePower>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let action = PowerAction::parse(&path).ok_or_else(|| {
        AppError::BadRequest("Unknown action; expected start, stop or restart".to_string())
    })?;

    let (job, phase) = queue_power_action(&state, &admin.username, action).await?;

    Ok(HttpResponse::Accepted().json(serde_json::json!({
        "job": job,
        "action": action.as_str(),

        "phase": phase.as_str(),
    })))
}

/// Starts, stops or restarts the server on behalf of `username`, and returns
/// the job to follow it by.
///
/// Every route that changes the server's power state goes through here, so
/// each one gets the same treatment: refused while a season is being ended,
/// recorded in the console audit log before anything happens, and a world
/// save first where the action stops the server. Callers decide who may ask.
pub(crate) async fn queue_power_action(
    state: &web::Data<AppState>,
    username: &str,
    action: PowerAction,
) -> Result<(String, Phase), AppError> {
    // Ending a season stops and starts the server itself, and deletes the
    // world while it is down; a start from here in the middle would race it.
    if crate::season::end::archive_running() {
        return Err(AppError::Conflict(
            "The world is being archived (autosave is paused meanwhile); try again once that has finished".to_string(),
        ));
    }
    if let Some(why) = crate::season::end::busy_reason() {
        return Err(AppError::Conflict(format!(
            "{why}; the server is started again when that finishes, if it was running"
        )));
    }
    // Updating the software stops the server, swaps its jar and starts it.
    if crate::console::software::is_running() {
        return Err(AppError::Conflict(
            "The server software is being updated; the server is started again when that finishes".to_string(),
        ));
    }
    // A season end queued for the next restart: this is that restart. It
    // goes first; a queued software update waits for the restart after.
    if let Some(started) = crate::routes::season::end_queued_season(state, username, action).await? {
        return Ok(started);
    }
    // A software update queued for the next restart: likewise.
    if let Some(started) = crate::routes::software::install_queued(state, username, action).await? {
        return Ok(started);
    }
    // Staged mods and plugins queued to be applied at the next restart.
    if let Some(started) = crate::routes::mods::apply_queued(state, username, action).await? {
        return Ok(started);
    }

    log::info!("console power action by {}: {}", username, action.as_str());

    let record = audit::begin(&state.pool, username, Kind::Power, action.as_str(), None)
        .await
        .map_err(|e| {
            log::error!("console: refusing to {} unrecorded: {e}", action.as_str());
            AppError::Internal(
                "The action was not run: it could not be recorded in the audit log".to_string(),
            )
        })?;

    let phase = if action.saves_first() {
        Phase::Saving
    } else {
        Phase::Queued
    };
    let job = state.power_jobs.open(action, phase);

    let worker = state.clone();
    let worker_job = job.clone();
    tokio::spawn(async move {
        run_power_action(worker, record, action, worker_job).await;
    });

    Ok((job, phase))
}

/// Starts the server for any signed-in player, but only when it is stopped.
///
/// "Start the server" is a documented player feature (`POST /api/startserver`
/// and `/api/v1/startserver`). It needs no permission, so it must not be able
/// to do anything a start could not undo: it is refused unless the sidecar
/// reports the server as stopped, which rules out restarting a running server
/// and racing a stop or restart already under way, and it shares the season
/// lock and audit trail with the panel's power buttons.
pub(crate) async fn start_stopped_server(
    state: &web::Data<AppState>,
    username: &str,
) -> Result<HttpResponse, AppError> {
    match control::status(&state.config.control_dir).await {
        control::ServerState::Stopped => {}
        control::ServerState::Running => {
            return Err(AppError::Conflict("The server is already running".to_string()));
        }
        control::ServerState::Unknown => {
            return Err(AppError::ServiceUnavailable(
                "Server control is unavailable right now".to_string(),
            ));
        }
    }

    let (job, _) = queue_power_action(state, username, PowerAction::Start).await?;

    Ok(HttpResponse::Accepted().json(serde_json::json!({
        "message": "Server start queued",
        "job": job,
    })))
}

async fn run_power_action(
    state: web::Data<AppState>,
    record: audit::Record,
    action: PowerAction,
    job: String,
) {

    let mut saved = None;
    if action.saves_first() {
        let outcome = flush_saves(&state).await;
        if let Err(why) = &outcome {
            let why = why.clone();
            state.power_jobs.update(&job, |tracked| {
                tracked.save_error = Some(why);
            });
        }
        saved = Some(outcome);
    }

    let queued = control::request(&state.config.control_dir, action, &job)
        .await
        .map_err(|e| {
            log::error!(
                "console: cannot queue {} for the sidecar: {}",
                action.as_str(),
                e
            );
            "Server control is unavailable".to_string()
        });

    match &queued {
        Ok(()) => state.power_jobs.update(&job, |tracked| {
            tracked.phase = Phase::Queued;
        }),
        Err(why) => {
            let why = why.clone();
            state.power_jobs.update(&job, |tracked| {
                tracked.phase = Phase::Failed;
                tracked.error = Some(why);
            });
        }
    }

    // The save is part of the record: "restarted, and the save before it did
    // not go through" is the line that explains a rollback afterwards.
    match (&queued, saved.as_ref()) {
        (Ok(_), Some(Err(why))) => {
            audit::finish(
                &state.pool,
                &state.console.audit,
                record,
                Outcome::Ok,
                Some(&format!("world was not saved first: {why}")),
            )
            .await;
        }
        _ => {
            audit::settle(&state.pool, &state.console.audit, record, queued.as_ref())
                .await
                .ok();
        }
    }
}

/// GET /api/admin/console/power/result/{job} — how a power action went
async fn power_result(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let job = path.into_inner();
    if !control::is_job_id(&job) {
        return Err(AppError::BadRequest(
            "That is not a power action id".to_string(),
        ));
    }

    let mut tracked = state.power_jobs.get(&job).ok_or_else(|| {
        AppError::NotFound("That power action is no longer being tracked".to_string())
    })?;

    // Once it is with the sidecar, the sidecar owns the outcome.
    if tracked.phase == Phase::Queued {
        if let Some(result) = control::result(&state.config.control_dir, &job).await {
            tracked.phase = if result.ok() {
                Phase::Done
            } else {
                Phase::Failed
            };
            if !result.ok() {
                tracked.error = Some(if result.output.is_empty() {
                    format!("the server control exited with status {}", result.code)
                } else {
                    result.output.clone()
                });
            }
            tracked.output = Some(result.output);

            let settled = tracked.clone();
            state.power_jobs.update(&job, |stored| {
                stored.phase = settled.phase;
                stored.error = settled.error.clone();
                stored.output = settled.output.clone();
            });
        }
    }

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "job": job,
        "action": tracked.action,
        "phase": tracked.phase.as_str(),
        "done": tracked.phase.is_final(),
        // Separate from `error`, because a restart that happened after a failed
        // save is a success with a warning attached, not a failure.
        "saveError": tracked.save_error,
        "error": tracked.error,
        // This action is ending that season; follow it in the Archives view.
        "seasonEnd": tracked.season_end,
        // This action is installing that Arclight version; follow it on the
        // Console's Software line.
        "softwareUpdate": tracked.software_update,
        // This action is applying the staged mods and plugins; follow it in
        // the Archives view.
        "modsApply": tracked.mods_apply,
    })))
}

/// GET /api/admin/console/restart-schedule -- the daily restarts, and when
/// the next one is.
async fn get_restart_schedule(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let schedule = crate::console::schedule::read(&state.config.restart_schedule_path)
        .await
        .map_err(AppError::Internal)?;
    let next = schedule.next_after(chrono::Utc::now());
    Ok(HttpResponse::Ok().json(serde_json::json!({ "schedule": schedule, "next": next })))
}

/// PUT /api/admin/console/restart-schedule
async fn put_restart_schedule(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::ConsolePower>,
    body: web::Json<crate::console::schedule::Schedule>,
) -> Result<HttpResponse, AppError> {
    require_panel_header(&req, "The restart schedule can only be changed from the admin panel")?;
    let schedule = body.into_inner().validate().map_err(AppError::BadRequest)?;
    let what = if schedule.enabled {
        format!("restart daily at {} ({})", schedule.times.join(", "), schedule.timezone)
    } else {
        "turn off scheduled restarts".to_string()
    };
    let record = audit_or_refuse(&state, &admin, Kind::Power, &what, None).await?;
    let written = crate::console::schedule::write(&state.config.restart_schedule_path, &schedule).await;
    audit::settle(&state.pool, &state.console.audit, record, written.as_ref().map(|_| ()).map_err(|e| e.to_string()))
        .await
        .map_err(|e| {
            log::error!("console: couldn't save the restart schedule: {e}");
            AppError::Internal("The schedule couldn't be saved".to_string())
        })?;
    let next = schedule.next_after(chrono::Utc::now());
    Ok(HttpResponse::Ok().json(serde_json::json!({ "schedule": schedule, "next": next })))
}

/// GET /api/admin/console/economy -- whether the shop, selling, /sendmoney
/// and balances are on.
async fn get_economy(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let economy = crate::console::economy::read(&state.config.economy_path).await.map_err(AppError::Internal)?;
    Ok(HttpResponse::Ok().json(economy))
}

#[derive(Deserialize)]
struct EconomyBody {
    enabled: bool,
}

/// PUT /api/admin/console/economy `{"enabled": bool}` -- ServerSideUtils
/// picks it up within two seconds, or at its next start.
async fn put_economy(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::EconomyManage>,
    body: web::Json<EconomyBody>,
) -> Result<HttpResponse, AppError> {
    require_panel_header(&req, "The economy can only be switched from the admin panel")?;
    let enabled = body.enabled;
    let what = if enabled { "turn the economy on" } else { "turn the economy off" };
    let record = audit_or_refuse(&state, &admin, Kind::Economy, what, None).await?;
    let written = crate::console::economy::write(&state.config.economy_path, enabled, &admin.username).await;
    let economy = audit::settle(&state.pool, &state.console.audit, record, written).await.map_err(|e| {
        log::error!("console: couldn't save the economy setting: {e}");
        AppError::Internal("The economy setting couldn't be saved".to_string())
    })?;
    log::info!("console: {} turned the economy {}", admin.username, if enabled { "on" } else { "off" });
    Ok(HttpResponse::Ok().json(crate::console::economy::State { economy, problem: None }))
}

/// Write every player and every loaded chunk to disk, and wait for it.
///
/// `save-all flush` is synchronous: the reply does not arrive until the server
/// has finished writing. Waiting for it is the entire point — queueing a stop
/// while the save is still running puts us back where we started.
///
/// The wait is long ([`SLOW_COMMAND_TIMEOUT`]) because a large modded world
/// takes far longer than an ordinary command. A timeout here does not stop the
/// save, which runs to completion server-side regardless; it only means this
/// could not confirm it finished, which is reported rather than assumed away.
async fn flush_saves(state: &AppState) -> Result<(), String> {
    if !state.rcon.is_configured() {
        return Err("RCON is not configured, so nothing could be saved first".to_string());
    }

    match state
        .rcon
        .execute_within("save-all flush", crate::rcon::SLOW_COMMAND_TIMEOUT)
        .await
    {
        Ok(reply) => {
            log::info!("console: saved before power action: {}", reply.trim());
            Ok(())
        }
        Err(e) => {
            log::error!("console: could not save before a power action: {e}");
            Err(e.user_message())
        }
    }
}

/// GET /api/admin/console/power/status — what the sidecar last observed.
async fn power_status(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let state_now = control::status(&state.config.control_dir).await;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "state": state_now.as_str(),
        "running": state_now == control::ServerState::Running,
    })))
}

/// Who is online, reconciling against the server itself only when the live set
/// has gone stale.
///
/// Presence is maintained from the log stream, so the usual cost of this is
/// nothing at all. The occasional `list` exists because the log reports
/// *changes* — it can say Steve left, but never that Steve was there to begin
/// with.
async fn online_now(state: &AppState) -> (Vec<String>, Option<String>) {
    if !state.presence.needs_sync() {
        return (state.presence.names(), None);
    }

    let online = state.snapshot.online(&state.rcon).await;

    // An empty name list is only believed when the server said zero — see
    // `Online::is_readable`. `list` replies are rewritten freely by plugins,
    // and one that yields no names may mean nobody is on *or* that the wording
    // is one the parser cannot read. This server's reply is the second kind, so
    // trusting it blanked the roster every reconcile: the log put a player
    // online the instant they joined, and five minutes later this wiped them
    // again. They reappeared only by rejoining, which is a fresh log line.
    //
    // Same principle as the RCON error — an unreachable server is not an empty
    // one, and neither is an unreadable answer.
    match &online.rcon_error {
        None if online.is_readable() => state.presence.replace(&online.names),
        // Keeps the last known set rather than blanking it.
        _ => state.presence.record_failure(),
    }

    (state.presence.names(), online.rcon_error.clone())
}

/// GET /api/admin/console/online — who is on the server right now.
///
/// Split out from `/stats` precisely because it is cheap: the UI polls this
/// often enough to feel live, which would be unaffordable for anything that
/// costs an RCON command.
pub(crate) async fn online_players(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let (names, rcon_error) = online_now(&state).await;
    let max_players = state.max_players.read().map(|m| *m).unwrap_or(0);

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "count": names.len(),
        "max": max_players,
        "names": names,
        "rconError": rcon_error,
    })))
}

/// GET /api/admin/console/stats — health of the server at a glance.
///
/// Three sources merged into one payload so the panel is a single poll: the
/// sidecar's container stats, the sidecar's power state, and a cached probe of
/// the game server itself.
pub(crate) async fn server_stats(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let health = state.snapshot.health(&state.rcon).await;
    let container = stats::read_container_stats(&state.config.control_dir, STATS_MAX_AGE).await;
    let power = control::status(&state.config.control_dir).await;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "state": power.as_str(),
        // Null rather than zeroes wherever the number is genuinely unknown, so
        // the UI can say "unavailable" instead of implying a reading of zero.
        "tps": health.tps,
        "heap": health.heap,
        "container": container,
        // No player figures here on purpose: /online owns them, and two
        // endpoints reporting the same count on different schedules would
        // visibly disagree with each other.
        "rconError": health.rcon_error,
    })))
}

/// GET /api/admin/console/players — everyone who has ever joined.
pub(crate) async fn list_players(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let (online, rcon_error) = online_now(&state).await;
    let roster = players::load_roster(&state.config.server_properties_path, &online).await;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "players": roster,
        // The roster itself comes off disk and so is always available; only the
        // online flags depend on the presence set. Reporting the failure
        // separately lets the UI show the list and note that live status is
        // missing.
        "rconError": rcon_error,
    })))
}

#[derive(Deserialize)]
struct InventoryQuery {
    /// `?live=<name>` asks the server itself for this player's inventory, using
    /// the name because `/data get` selects by name rather than by UUID. The
    /// UUID in the path still identifies whose file to fall back to.
    live: Option<String>,
    /// `?world=<name>` reads the inventory Multiverse-Inventories stored for
    /// that world instead of the one the player is carrying now. `kind` says
    /// whether the name is a world or a group, and `profile` picks a game-mode
    /// profile out of the file.
    world: Option<String>,
    kind: Option<String>,
    profile: Option<String>,
    /// The player's name, for plugin versions that key files by name.
    name: Option<String>,
}

/// A player name from the query, validated because it becomes a filename.
fn query_name(raw: Option<&str>) -> Result<Option<String>, AppError> {
    match raw.map(str::trim).filter(|n| !n.is_empty()) {
        None => Ok(None),
        Some(name) if players::is_valid_name(name) => Ok(Some(name.to_string())),
        Some(_) => Err(AppError::BadRequest(
            "That is not a valid Minecraft username".to_string(),
        )),
    }
}

/// The world-specific half of [`player_inventory`].
///
/// Never live: the plugin only writes these files when a player leaves the
/// world (or the server), so they describe what was left behind. The world the
/// player is standing in right now is the default view's job.
async fn stored_world_inventory(
    state: &AppState,
    uuid: &str,
    world: &str,
    query: &InventoryQuery,
) -> Result<HttpResponse, AppError> {
    let kind = ContainerKind::parse(query.kind.as_deref().unwrap_or(""))
        .ok_or_else(|| AppError::BadRequest("kind must be world or group".to_string()))?;
    if !multiverse::is_valid_container(world) {
        return Err(AppError::BadRequest("That is not a valid world name".to_string()));
    }
    let name = query_name(query.name.as_deref())?;

    let namespaces = state.textures.mod_namespaces().await;
    let stored = multiverse::load(
        &state.config.server_properties_path,
        kind,
        world,
        uuid,
        name.as_deref(),
        query.profile.as_deref().map(str::trim).filter(|p| !p.is_empty()),
        &namespaces,
    )
    .await
    .map_err(|e| match e {
        InventoryError::Missing => AppError::NotFound(
            "This player has no stored inventory for that world".to_string(),
        ),
        InventoryError::Unreadable(why) => {
            log::error!("console: cannot read Multiverse inventory {world} for {uuid}: {why}");
            AppError::Internal("Could not read this player's stored inventory".to_string())
        }
    })?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "uuid": uuid,
        "source": "multiverse",
        "vitalsSource": "saved",
        "savedAt": stored.saved_at,
        "liveError": null,
        "world": world,
        "worldKind": kind,
        "profile": stored.profile,
        "profiles": stored.profiles,
        "items": stored.snapshot.item_count(),
        "inventory": stored.snapshot,
    })))
}

#[derive(Deserialize)]
struct WorldsQuery {
    name: Option<String>,
}

/// GET /api/admin/console/players/{uuid}/worlds — the worlds and groups
/// Multiverse-Inventories holds a stored inventory for, for the Overview's
/// world picker. Empty when the plugin is not installed.
async fn player_worlds(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    path: web::Path<String>,
    query: web::Query<WorldsQuery>,
) -> Result<HttpResponse, AppError> {
    let uuid = path.into_inner().trim().to_ascii_lowercase();
    if !inventory::is_canonical_uuid(&uuid) {
        return Err(AppError::BadRequest(
            "That is not a valid player UUID".to_string(),
        ));
    }
    let name = query_name(query.name.as_deref())?;

    let worlds = multiverse::list_containers(
        &state.config.server_properties_path,
        &uuid,
        name.as_deref(),
    )
    .await;

    Ok(HttpResponse::Ok().json(serde_json::json!({ "uuid": uuid, "worlds": worlds })))
}

/// Ask the running server for one player's live inventory.
///
/// Returns `Ok(None)` when the server answered but had nothing usable — the
/// player logged off between the roster load and this request being the normal
/// way that happens — so the caller can fall back to the saved file rather than
/// report a failure the operator can do nothing about.
async fn live_inventory(
    state: &AppState,
    player: &str,
) -> Result<Option<inventory::PlayerSnapshot>, String> {
    if !state.rcon.is_configured() {
        return Err("RCON is not configured on this server".to_string());
    }

    let mut replies: Vec<(&str, String)> = Vec::new();
    for path in inventory::LIVE_PATHS {
        let Some(command) = inventory::live_command(player, path) else {
            return Err("That is not a valid Minecraft username".to_string());
        };

        match state.rcon.execute(&command).await {
            Ok(output) => replies.push((path, output)),
            // One failed path is survivable; a dead connection is not, and
            // retrying the remaining three would just wait out three timeouts.
            Err(e) => return Err(e.user_message()),
        }
    }

    let root = inventory::live_root(&replies);
    if !inventory::live_root_is_usable(&root) {
        return Ok(None);
    }

    Ok(Some(inventory::snapshot_from_root(&root)))
}

/// GET /api/admin/console/players/{uuid}/inventory — what a player is carrying.
///
/// Two sources, and the response says which one answered. `?live=<name>` reads
/// the player out of the running server over RCON, which is exact but only
/// possible while they are online. Everything else — and any live read that
/// does not come back — falls back to their `playerdata` file, which exists for
/// everyone who has ever joined but is only as fresh as the last autosave.
async fn player_inventory(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    path: web::Path<String>,
    query: web::Query<InventoryQuery>,
) -> Result<HttpResponse, AppError> {
    let uuid = path.into_inner().trim().to_ascii_lowercase();

    // The UUID becomes a filename, so a value that could not name a player file
    // is refused outright rather than cleaned up into one that could.
    if !inventory::is_canonical_uuid(&uuid) {
        return Err(AppError::BadRequest(
            "That is not a valid player UUID".to_string(),
        ));
    }

    if let Some(world) = query.world.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        return stored_world_inventory(&state, &uuid, world, &query).await;
    }

    let mut live_error: Option<String> = None;
    let mut live_snapshot: Option<inventory::PlayerSnapshot> = None;

    if let Some(name) = query.live.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        match live_inventory(&state, name).await {
            Ok(Some(snapshot)) => live_snapshot = Some(snapshot),
            Ok(None) => {
                live_error = Some("The server had no live data for that player".to_string())
            }
            Err(why) => {
                log::warn!("console: live inventory for {name} failed: {why}");
                live_error = Some(why);
            }
        }
    }

    // The file is read even in live mode: it is the only source for `savedAt`,
    // and its vitals fill the header when the live paths do not carry them.
    let saved = inventory::load_snapshot(&state.config.server_properties_path, &uuid).await;

    // Whether any part of the header had to come off disk. Only meaningful on
    // the live path; a saved read is stale by definition and says so already.
    let mut vitals_borrowed = false;

    let (snapshot, source, saved_at) = match (live_snapshot, saved) {
        (Some(mut live), saved) => {
            let saved_at = match saved {
                Ok((from_file, saved_at)) => {
                    // The live paths carry vitals now, so the file is a
                    // backstop rather than the source: it covers any field the
                    // server did not answer for and leaves the rest alone.
                    vitals_borrowed = live.vitals.fill_gaps_from(&from_file.vitals);
                    saved_at
                }
                Err(_) => None,
            };
            (live, "live", saved_at)
        }
        (None, Ok((from_file, saved_at))) => (from_file, "saved", saved_at),
        (None, Err(e)) => {
            return Err(match e {
                InventoryError::Missing => AppError::NotFound(
                    "This player has no saved data on the server yet".to_string(),
                ),
                InventoryError::Unreadable(why) => {
                    log::error!("console: cannot read playerdata for {uuid}: {why}");
                    AppError::Internal("Could not read this player's saved data".to_string())
                }
            })
        }
    };

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "uuid": uuid,
        "source": source,
        // Separate from `source` because the two can disagree: a live inventory
        // whose health reply did not parse is "live" with "mixed" vitals, and
        // the bars are the one place where that difference matters.
        "vitalsSource": match (source, vitals_borrowed) {
            ("live", false) => "live",
            ("live", true) => "mixed",
            _ => "saved",
        },
        "savedAt": saved_at,
        "liveError": live_error,
        "items": snapshot.item_count(),
        "inventory": snapshot,
    })))
}

/// GET /api/admin/console/item-texture/{namespace}/{name} — item artwork.
///
/// Cached on disk after the first request, so this is a file read in the steady
/// state. A miss is a 404 rather than a placeholder image: the panel already
/// draws its own fallback tile, and a real 404 lets the browser's cache
/// remember the gap.
///
/// Note the deliberately absent `.png`. The content type is what identifies the
/// payload, and an extension in the path only invites a reverse proxy to treat
/// the URL as a static asset — a `location ~* \.png$` rule in nginx takes
/// precedence over a `location /api/` prefix, which would quietly answer every
/// one of these from the web root instead of forwarding it here. A trailing
/// extension is still accepted so an older cached page keeps working.
async fn item_texture(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, AppError> {
    let (namespace, file) = path.into_inner();
    let name = file.trim_end_matches(".png");

    match state.textures.get(&namespace, name).await {
        Ok(bytes) => Ok(HttpResponse::Ok()
            .content_type("image/png")
            // Private because the route is behind an admin session, so a shared
            // cache must not hold it. Immutable because a texture for a given
            // Minecraft version never changes — which is what keeps an
            // inventory full of images from costing an auth query per slot on
            // every open.
            .insert_header(("Cache-Control", "private, max-age=2592000, immutable"))
            .body(bytes)),
        Err(TextureError::BadId) => Err(AppError::BadRequest("Not a valid item id".to_string())),
        Err(TextureError::Missing) => {
            Err(AppError::NotFound("No texture for that item".to_string()))
        }
        // Deliberately not a 404. The panel falls back to its initials tile
        // either way, but a wall of 404s reads as "these items have no art"
        // while a wall of 500s carrying this message reads as "this server
        // cannot reach the mirror" — and only one of those is something an
        // operator can act on.
        Err(TextureError::Unreachable(why)) => Err(AppError::Internal(format!(
            "Could not reach the texture mirror: {why}"
        ))),
        Err(TextureError::Cache(why)) => {
            log::error!("textures: cache is not writable: {why}");
            Err(AppError::Internal("Texture cache is unavailable".to_string()))
        }
    }
}

#[derive(Deserialize)]
struct PlayerActionBody {
    player: String,
    #[serde(default)]
    reason: Option<String>,
}

/// POST /api/admin/console/players/{action} — op, kick, ban and friends.
async fn player_action(
    state: web::Data<AppState>,
    admin: Require<perm::ConsolePlayers>,
    path: web::Path<String>,
    body: web::Json<PlayerActionBody>,
) -> Result<HttpResponse, AppError> {
    let action = PlayerAction::parse(&path).ok_or_else(|| {
        AppError::BadRequest(format!(
            "Unknown player action; expected one of {}",
            PlayerAction::NAMES.join(", ")
        ))
    })?;

    let player = body.player.trim();
    if !players::is_valid_name(player) {
        return Err(AppError::BadRequest(
            "That is not a valid Minecraft username".to_string(),
        ));
    }

    let command = players::command_for(action, player, body.reason.as_deref());

    // Who did what to whom.
    log::info!("console player action by {}: {}", admin.username, command);
    let record =
        audit_or_refuse(&state, &admin, Kind::Player, &command, Some(player)).await?;

    let output = audit::settle(
        &state.pool,
        &state.console.audit,
        record,
        run_rcon(&state, &command).await,
    )
    .await?;

    // The roster is about to be out of date by exactly the change just made.
    state.snapshot.invalidate().await;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "command": command,
        "output": strip_ansi(output.trim()),
    })))
}

#[derive(Deserialize)]
struct OfflineVitalBody {
    /// "heal", "feed" or "starve". Not "kill" — see below.
    action: String,
}

/// POST /api/admin/console/players/{uuid}/vitals — heal, feed or starve someone
/// who is not online.
///
/// The online buttons go through RCON, and cannot work here: every Minecraft
/// command that touches health or hunger selects a loaded entity, and an
/// offline player is not one. So this edits their `playerdata` file directly,
/// which is the same file the Overview already reads — for anyone offline, that
/// file *is* the player.
///
/// Kill has no offline form and is deliberately absent. Heal, feed and starve
/// describe a state to leave someone in; killing describes something that
/// happens to a player who is there to have it happen to them.
async fn offline_vitals(
    state: web::Data<AppState>,
    admin: Require<perm::ConsolePlayers>,
    path: web::Path<String>,
    body: web::Json<OfflineVitalBody>,
) -> Result<HttpResponse, AppError> {
    let uuid = path.into_inner().trim().to_ascii_lowercase();

    // Becomes a filename, so anything that could not name a player file is
    // refused outright rather than cleaned up into one that could.
    if !inventory::is_canonical_uuid(&uuid) {
        return Err(AppError::BadRequest(
            "That is not a valid player UUID".to_string(),
        ));
    }

    let vital = inventory::OfflineVital::parse(&body.action).ok_or_else(|| {
        AppError::BadRequest(
            "Unknown action; expected one of heal, feed, starve".to_string(),
        )
    })?;

    // Refused rather than attempted for an online player. The server holds
    // their state in memory and writes the file at the next autosave, so the
    // edit would apply, disappear minutes later, and look like a bug in this
    // endpoint rather than the misuse it is.
    let (online, _) = online_now(&state).await;
    let roster = players::load_roster(&state.config.server_properties_path, &online).await;
    if roster
        .iter()
        .any(|player| player.uuid.as_deref() == Some(uuid.as_str()) && player.online)
    {
        return Err(AppError::BadRequest(
            "That player is online — use the buttons on a running server, which take effect \
             immediately. Editing their saved file would be overwritten at the next autosave."
                .to_string(),
        ));
    }

    log::info!(
        "console offline vitals by {}: {} {}",
        admin.username,
        vital.as_str(),
        uuid
    );
    // The command column holds what was done, not a command string — there is
    // no command here, which is the point of recording it the same way.
    let record = audit_or_refuse(
        &state,
        &admin,
        Kind::Vitals,
        &format!("{} (offline, saved file)", vital.as_str()),
        Some(&uuid),
    )
    .await?;

    let edit = inventory::apply_offline_vital(
        &state.config.server_properties_path,
        &uuid,
        vital,
    )
    .await
    .map_err(|e| match e {
        InventoryError::Missing => {
            AppError::NotFound("This player has no saved data on the server yet".to_string())
        }
        InventoryError::Unreadable(why) => {
            log::error!("console: offline vitals for {uuid} failed: {why}");
            // The message is written for an operator to act on, so it is
            // passed through rather than replaced with a generic failure.
            AppError::BadRequest(why)
        }
    });

    let snapshot = audit::settle(&state.pool, &state.console.audit, record, edit).await?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "uuid": uuid,
        "action": vital.as_str(),
        "vitals": snapshot.vitals,
    })))
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<u32>,
    /// Narrow to one operator, which is the shape the question gets asked in.
    user: Option<String>,
}

/// GET /api/admin/console/audit — who ran what, newest first.
///
/// The live stream carries attribution as it happens; this is the same record
/// afterwards, which is when it is actually needed. Read-only and admin-only:
/// there is deliberately no route that edits or deletes an entry, because a
/// record an operator can revise is not one that settles an argument about an
/// operator.
async fn audit_history(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
    query: web::Query<AuditQuery>,
) -> Result<HttpResponse, AppError> {
    let user = query
        .user
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());

    let entries = audit::recent(&state.pool, query.limit, user)
        .await
        .map_err(|e| {
            log::error!("console: cannot read the audit log: {e}");
            AppError::Internal("Could not read the audit log".to_string())
        })?;

    Ok(HttpResponse::Ok().json(serde_json::json!({ "entries": entries })))
}

/// GET /api/admin/console/download — the raw `latest.log`.
async fn download_log(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleView>,
) -> Result<HttpResponse, AppError> {
    let path = &state.config.minecraft_log_path;

    // `NamedFile` streams the file rather than buffering it. On a busy server
    // `latest.log` reaches hundreds of megabytes, so reading it into a Vec
    // would spike memory by that much per concurrent download.
    let file = actix_files::NamedFile::open_async(path).await.map_err(|e| {
        log::error!("console: cannot open {}: {}", path, e);
        AppError::NotFound("Log file is not available".to_string())
    })?;

    Ok(file
        // `mime` reached through mime_guess, which already ships it, rather
        // than adding a direct dependency for one constant.
        .set_content_type(mime_guess::mime::TEXT_PLAIN_UTF_8)
        .set_content_disposition(actix_web::http::header::ContentDisposition {
            disposition: actix_web::http::header::DispositionType::Attachment,
            parameters: vec![actix_web::http::header::DispositionParam::Filename(
                "latest.log".to_string(),
            )],
        })
        .into_response(&req))
}

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
}

fn server_files(state: &AppState) -> ServerFiles {
    ServerFiles::new(&state.config.minecraft_server_dir, &state.config.server_files_deny)
        .with_writes(&state.config.server_files_readonly, &state.config.server_files_backup_dir)
}

/// Refuse a write that did not come from the panel's own pages.
///
/// The session cookie is SameSite=Lax, which stops other *sites* -- but this
/// one lives under go.ro, a shared dynamic-DNS domain, where other people's
/// hosts may count as the same site. A custom header settles it: a page on
/// another origin cannot send one without a CORS preflight, and CORS here
/// allows no custom headers at all. `Sec-Fetch-Site`, where the browser sends
/// it, must also say same-origin.
pub(crate) fn require_panel_request(req: &actix_web::HttpRequest) -> Result<(), AppError> {
    require_panel_header(req, "File changes are only accepted from the admin panel")
}

/// [`require_panel_request`] with the refusal worded for the caller.
pub(crate) fn require_panel_header(req: &actix_web::HttpRequest, refusal: &str) -> Result<(), AppError> {
    let headers = req.headers();
    let marked = headers.get("x-rd-panel").and_then(|v| v.to_str().ok()) == Some("1");
    let site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    if !marked || site.is_some_and(|s| s != "same-origin") {
        return Err(AppError::Forbidden(refusal.to_string()));
    }
    Ok(())
}

/// Run file-browser work on the blocking pool: it is all synchronous I/O.
async fn on_blocking_pool<T, F>(f: F) -> Result<T, AppError>
where
    F: FnOnce() -> Result<T, crate::console::files::FileError> + Send + 'static,
    T: Send + 'static,
{
    web::block(f)
        .await
        .map_err(|e| {
            log::error!("files: blocking task failed: {e}");
            AppError::Internal("Could not read the server's files".to_string())
        })?
        .map_err(AppError::from)
}

/// Headers for anything that carries a server file's contents.
///
/// Never cached, since a config can still hold something the masking missed,
/// and never interpreted: whatever is in the server directory -- an `.html`
/// a plugin exported, say -- must not run on this origin.
fn harden(resp: &mut HttpResponse) {
    use actix_web::http::header::{self, HeaderValue};
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
}

/// A download name safe to put in a header: ASCII letters, digits, `.`, `-`
/// and `_`, everything else replaced.
fn attachment_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    if safe.trim_matches('.').is_empty() { "download".to_string() } else { safe }
}

/// Record that someone read a file's contents, or refuse to hand them over.
///
/// Recorded after the file has been opened, so a mistyped path does not leave
/// an entry, but before a byte is sent: contents nobody can be shown to have
/// read are exactly what this exists to prevent.
async fn audit_file_read(
    state: &AppState,
    admin: &Principal,
    verb: &str,
    path: &str,
    masked: usize,
) -> Result<(), AppError> {
    let command = format!("{verb} {path}");
    let record = audit_or_refuse(state, admin, Kind::File, &command, Some(path)).await?;
    let detail = (masked > 0).then(|| {
        format!("{masked} secret value{} masked", if masked == 1 { "" } else { "s" })
    });
    audit::finish(&state.pool, &state.console.audit, record, Outcome::Ok, detail.as_deref()).await;
    Ok(())
}

/// GET /api/admin/console/files?path= -- list one folder of the server.
async fn list_files(
    state: web::Data<AppState>,
    _admin: Require<perm::ConsoleFiles>,
    query: web::Query<FileQuery>,
) -> Result<HttpResponse, AppError> {
    let files = server_files(&state);
    let path = query.into_inner().path;
    let listing = on_blocking_pool(move || files.list(&path)).await?;
    let mut resp = HttpResponse::Ok().json(listing);
    harden(&mut resp);
    Ok(resp)
}

/// GET /api/admin/console/files/view?path= -- the start of a file, as text,
/// with secrets masked.
async fn view_file(
    state: web::Data<AppState>,
    admin: Require<perm::ConsoleFiles>,
    query: web::Query<FileQuery>,
) -> Result<HttpResponse, AppError> {
    let files = server_files(&state);
    let path = query.into_inner().path;
    let preview = on_blocking_pool(move || files.preview(&path)).await?;

    // Opening a binary file returns no contents, so there is nothing to record.
    if !preview.binary {
        audit_file_read(&state, &admin, "view", &preview.path, preview.masked).await?;
    }

    let mut resp = HttpResponse::Ok().json(preview);
    harden(&mut resp);
    Ok(resp)
}

/// GET /api/admin/console/files/download?path= -- one file, as an attachment.
/// Config files have their secrets masked; everything else is streamed as-is.
async fn download_file(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::ConsoleFiles>,
    query: web::Query<FileQuery>,
) -> Result<HttpResponse, AppError> {
    use actix_web::http::header::{ContentDisposition, DispositionParam, DispositionType};

    let files = server_files(&state);
    let path = crate::console::files::normalize(&query.path)?;
    let requested = path.clone();
    let download = on_blocking_pool(move || files.download(&path)).await?;

    let masked = match &download {
        Download::Masked { masked, .. } => *masked,
        Download::Raw { .. } => 0,
    };
    audit_file_read(&state, &admin, "download", &requested, masked).await?;

    let disposition = ContentDisposition {
        disposition: DispositionType::Attachment,
        parameters: vec![DispositionParam::Filename(attachment_name(download.name()))],
    };

    let mut resp = match download {
        Download::Masked { bytes, .. } => HttpResponse::Ok()
            .content_type(mime_guess::mime::APPLICATION_OCTET_STREAM)
            .insert_header(disposition)
            .body(bytes),
        // Streamed rather than buffered: world backups and mod jars run to
        // gigabytes. Always octet-stream, whatever the extension says.
        Download::Raw { file, path, .. } => actix_files::NamedFile::from_file(file, path)
            .map_err(|e| {
                log::error!("files: cannot stream {requested}: {e}");
                AppError::Internal("Could not read the server's files".to_string())
            })?
            .set_content_type(mime_guess::mime::APPLICATION_OCTET_STREAM)
            .set_content_disposition(disposition)
            .into_response(&req),
    };
    harden(&mut resp);
    Ok(resp)
}

#[derive(Deserialize)]
struct SaveBody {
    path: String,
    content: String,
    version: String,
}

/// PUT /api/admin/console/files/content -- replace a text file with edited
/// contents. Masked secrets are restored, and every rule in
/// `console::files_write` applies.
async fn save_file(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::ConsoleEdit>,
    body: web::Json<SaveBody>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let SaveBody { path, content, version } = body.into_inner();
    let path = crate::console::files::normalize(&path)?;

    // Recorded before anything is written, refusals included: an attempt to
    // change a locked key is exactly what someone will later want to see.
    let record = audit_or_refuse(&state, &admin, Kind::File, &format!("edit {path}"), Some(&path))
        .await?;
    let files = server_files(&state);
    let target = path.clone();
    let result = on_blocking_pool(move || files.save(&target, &content, &version)).await;

    let detail = match &result {
        Ok(saved) if saved.unchanged => Some("no changes".to_string()),
        Ok(saved) if saved.restored > 0 => Some(format!(
            "{} masked value{} kept",
            saved.restored,
            if saved.restored == 1 { "" } else { "s" }
        )),
        Ok(_) => None,
        Err(e) => Some(e.to_string()),
    };
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;

    let saved = result?;
    log::info!("files: {} saved {}", admin.username, saved.path);
    Ok(HttpResponse::Ok().json(saved))
}

#[derive(Deserialize)]
struct UploadQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    overwrite: bool,
}

/// POST /api/admin/console/files/upload?path=<folder>&overwrite= -- one file,
/// as the multipart field `file`. Replacing an existing file is an edit, so it
/// also needs `console.edit`.
async fn upload_file(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::ConsoleUpload>,
    query: web::Query<UploadQuery>,
    mut payload: actix_multipart::Multipart,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let UploadQuery { path, overwrite } = query.into_inner();
    if overwrite && !admin.has(crate::access::Permission::ConsoleEdit) {
        return Err(AppError::Forbidden(
            "Replacing an existing file needs the console.edit permission".to_string(),
        ));
    }
    let folder = crate::console::files::normalize(&path)?;

    // The first `file` field; anything else is drained and ignored. The size
    // limit is enforced while reading, not taken from Content-Length.
    let mut upload: Option<(String, Vec<u8>)> = None;
    while let Some(field) = payload.next().await {
        let mut field =
            field.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
        let name = field
            .content_disposition()
            .filter(|cd| cd.get_name() == Some("file"))
            .and_then(|cd| cd.get_filename().map(str::to_string));
        let keep = upload.is_none() && name.is_some();
        let mut bytes = Vec::new();
        while let Some(chunk) = field.next().await {
            let chunk = chunk.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
            if keep {
                if bytes.len() + chunk.len() > MAX_UPLOAD_BYTES {
                    return Err(AppError::PayloadTooLarge(format!(
                        "Uploads can be at most {} MiB",
                        MAX_UPLOAD_BYTES / (1024 * 1024)
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
        }
        if keep {
            upload = name.map(|n| (n, bytes));
        }
    }
    let (name, bytes) =
        upload.ok_or_else(|| AppError::BadRequest("No file was sent".to_string()))?;
    // Before the audit entry, so what gets recorded is a name that passed.
    crate::console::files_write::check_upload_name(&name)?;

    let shown = crate::console::files::join(&folder, &name);
    // The panel's "New file" button is an empty upload; recorded as what it is.
    let verb = if overwrite {
        "replace"
    } else if bytes.is_empty() {
        "create"
    } else {
        "upload"
    };
    let record =
        audit_or_refuse(&state, &admin, Kind::File, &format!("{verb} {shown}"), Some(&shown)).await?;
    let files = server_files(&state);
    let result = on_blocking_pool(move || files.upload(&folder, &name, &bytes, overwrite)).await;
    let detail = match &result {
        Ok(up) => Some(format!("{} bytes{}", up.size, if up.replaced { ", previous version backed up" } else { "" })),
        Err(e) => Some(e.to_string()),
    };
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;

    let uploaded = result?;
    log::info!("files: {} uploaded {}", admin.username, uploaded.path);
    Ok(HttpResponse::Ok().json(uploaded))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/admin/console")
            .route("/stream", web::get().to(stream_log))
            .route("/command", web::post().to(run_command))
            .route("/download", web::get().to(download_log))
            .route("/files", web::get().to(list_files))
            .route("/files/view", web::get().to(view_file))
            .route("/files/download", web::get().to(download_file))
            // Its own resource for the body limit: actix's default of 32 KiB
            // is far below an editable file, which JSON escaping can grow.
            .service(
                web::resource("/files/content")
                    .app_data(web::JsonConfig::default().limit(MAX_EDIT_BYTES * 6 + 4096))
                    .route(web::put().to(save_file)),
            )
            .route("/files/upload", web::post().to(upload_file))
            .route("/stats", web::get().to(server_stats))
            .route("/audit", web::get().to(audit_history))
            .route("/online", web::get().to(online_players))
            .route("/players", web::get().to(list_players))
            // Three segments, so it cannot be swallowed by the two-segment
            // `{action}` route below.
            .route("/players/{uuid}/inventory", web::get().to(player_inventory))
            .route("/players/{uuid}/worlds", web::get().to(player_worlds))
            // Before `/players/{action}` so a UUID cannot be read as an action.
            .route("/players/{uuid}/vitals", web::post().to(offline_vitals))
            .route(
                "/item-texture/{namespace}/{name}",
                web::get().to(item_texture),
            )
            .route("/players/{action}", web::post().to(player_action))
            // Registered before the `{action}` catch-all so "status" is not
            // swallowed by it.
            .route("/power/status", web::get().to(power_status))
            // Three segments, so it cannot collide with `/power/{action}` --
            // but kept next to "status" because both are exceptions to it.
            .route("/power/result/{job}", web::get().to(power_result))
            .route("/power/{action}", web::post().to(power))
            .route("/restart-schedule", web::get().to(get_restart_schedule))
            .route("/restart-schedule", web::put().to(put_restart_schedule))
            .route("/economy", web::get().to(get_economy))
            .route("/economy", web::put().to(put_economy)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::LogHub;

    fn err_message(e: AppError) -> String {
        e.to_string()
    }

    /// Pull the next frame, failing rather than hanging if none arrives.
    async fn next_frame<S>(stream: &mut std::pin::Pin<Box<S>>) -> String
    where
        S: futures_util::Stream<Item = Result<web::Bytes, actix_web::Error>> + ?Sized,
    {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a frame within 2s")
            .expect("stream not exhausted")
            .expect("frame is not an error");
        String::from_utf8(frame.to_vec()).expect("frames are utf-8")
    }

    #[test]
    fn accepts_a_plain_command() {
        assert_eq!(validate_command("say hello").unwrap(), "say hello");
    }

    #[test]
    fn trims_surrounding_whitespace() {
        assert_eq!(validate_command("  list  ").unwrap(), "list");
    }

    #[test]
    fn strips_the_leading_slash() {
        // Operators type "/list" out of habit; RCON wants "list".
        assert_eq!(validate_command("/list").unwrap(), "list");
        assert_eq!(validate_command("  /say hi ").unwrap(), "say hi");
    }

    #[test]
    fn rejects_empty_and_whitespace_only() {
        assert!(matches!(validate_command(""), Err(AppError::BadRequest(_))));
        assert!(matches!(
            validate_command("   "),
            Err(AppError::BadRequest(_))
        ));
    }

    #[test]
    fn rejects_control_characters() {
        // A newline would let one request smuggle a second command through.
        let err = validate_command("say hi\nop attacker").unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
        assert!(err_message(err).contains("control characters"));
    }

    #[test]
    fn rejects_oversized_commands() {
        let long = "a".repeat(513);
        assert!(matches!(
            validate_command(&long),
            Err(AppError::BadRequest(_))
        ));
        // The boundary itself is allowed.
        assert!(validate_command(&"a".repeat(512)).is_ok());
    }

    #[test]
    fn length_is_measured_in_characters_not_bytes() {
        // 300 multi-byte characters is well under the limit, but would exceed
        // it if the check counted bytes.
        let multibyte = "é".repeat(300);
        assert!(validate_command(&multibyte).is_ok());
    }

    /* ------------------------------------------------ attribution channel */

    /// The property the whole audit design rests on: an operator's identity
    /// arrives on a channel that server output cannot reach.
    ///
    /// Anyone who can make the server print a line — `/say`, or just typing in
    /// chat — can print one that *reads* like an attribution. On a single
    /// channel that would be indistinguishable from a real one, and forging an
    /// accusation would be a chat message. Here, a log line that impersonates
    /// an audit entry word for word still comes out as an unnamed frame.
    #[tokio::test]
    async fn a_forged_log_line_cannot_arrive_as_an_audit_entry() {
        let log = LogHub::new(10);
        let audit = LogHub::new(10);

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));
        let _head = next_frame(&mut stream).await;

        // Someone in chat doing their best impression of an audit entry.
        let forgery = r#"{"username":"someone-else","command":"ban Steve"}"#;
        log.push(format!("[12:00:00] [Server thread/INFO]: <Mallory> {forgery}"));

        let frame = next_frame(&mut stream).await;
        assert!(
            !frame.starts_with("event: "),
            "server output must stay unnamed: {frame}"
        );
        assert!(!frame.contains("event: audit"), "and must not be an audit frame");
        assert!(frame.contains(forgery), "but is still shown as the log line it is");
    }

    #[tokio::test]
    async fn an_audit_entry_arrives_on_its_own_named_event() {
        let log = LogHub::new(10);
        let audit = LogHub::new(10);

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));
        let _head = next_frame(&mut stream).await;

        audit.push(r#"{"username":"bs","command":"ban Steve"}"#);

        let frame = next_frame(&mut stream).await;
        assert_eq!(
            frame,
            "event: audit\ndata: {\"username\":\"bs\",\"command\":\"ban Steve\"}\n\n"
        );
    }

    /// A console opened after the fact still shows what it missed, so an
    /// operator joining mid-argument sees the actions rather than only the
    /// next one.
    #[tokio::test]
    async fn the_opening_frame_replays_attribution_alongside_the_log() {
        let log = LogHub::new(10);
        let audit = LogHub::new(10);

        log.push("[12:00:00] [Server thread/INFO]: Done");
        audit.push(r#"{"username":"bs","command":"ban Steve"}"#);

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));

        let head = next_frame(&mut stream).await;
        assert!(head.contains("data: [12:00:00] [Server thread/INFO]: Done\n\n"));
        assert!(head.contains("event: audit\ndata: {\"username\":\"bs\""));
    }

    /// The bug this ordering exists for.
    ///
    /// Live, the two channels interleave naturally: an attribution line arrives
    /// when the command runs and the log line it produced a moment later. On
    /// reload the replay used to send the whole log buffer and then the whole
    /// audit buffer, so every attribution line landed in a block at the bottom,
    /// detached from the commands it described. The same session had to read
    /// completely differently depending on whether you had refreshed.
    #[tokio::test]
    async fn a_reload_replays_both_channels_in_arrival_order() {
        let log = LogHub::new(20);
        let audit = LogHub::new(20);

        // Two commands, each attributed and then echoed by the server.
        audit.push(r#"{"id":1,"command":"say one"}"#);
        log.push("[08:42:47] [Server thread/INFO]: [Rcon] one");
        audit.push(r#"{"id":2,"command":"say two"}"#);
        log.push("[08:43:14] [Server thread/INFO]: [Rcon] two");

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));

        let head = next_frame(&mut stream).await;
        let order: Vec<&str> = head
            .lines()
            .filter(|line| line.starts_with("event: ") || line.starts_with("data: "))
            .collect();

        assert_eq!(
            order,
            vec![
                "event: audit",
                r#"data: {"id":1,"command":"say one"}"#,
                "data: [08:42:47] [Server thread/INFO]: [Rcon] one",
                "event: audit",
                r#"data: {"id":2,"command":"say two"}"#,
                "data: [08:43:14] [Server thread/INFO]: [Rcon] two",
            ],
            "each entry must sit next to the line its command produced"
        );
    }

    /// Attribution is never dropped for being older than the log. An entry
    /// that arrived just before the oldest retained log line is the one that
    /// explains it, and cutting there would eat exactly that.
    #[tokio::test]
    async fn attribution_before_the_first_log_line_is_still_replayed() {
        let log = LogHub::new(20);
        let audit = LogHub::new(20);

        audit.push(r#"{"id":1,"command":"say one"}"#);
        log.push("[08:42:47] [Server thread/INFO]: [Rcon] one");

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));

        let head = next_frame(&mut stream).await;
        assert!(head.contains("say one"), "kept: {head}");
        assert!(
            head.find("say one") < head.find("[Rcon] one"),
            "and still ahead of the line it produced: {head}"
        );
    }

    /// A console with nothing in its log still replays what was done to it.
    #[tokio::test]
    async fn attribution_survives_an_empty_log_backlog() {
        let log = LogHub::new(20);
        let audit = LogHub::new(20);
        audit.push(r#"{"id":1,"command":"say hello"}"#);

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));

        assert!(next_frame(&mut stream).await.contains("say hello"));
    }

    /// Both channels feed one stream, and neither starves the other.
    #[tokio::test]
    async fn log_and_audit_lines_interleave() {
        let log = LogHub::new(10);
        let audit = LogHub::new(10);

        let (backlog, rx) = log.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(audit.subscribe()),
            Duration::from_secs(30),
        ));
        let _head = next_frame(&mut stream).await;

        audit.push(r#"{"id":1}"#);
        assert!(next_frame(&mut stream).await.starts_with("event: audit\n"));

        log.push("[12:00:01] [Server thread/INFO]: still here");
        let frame = next_frame(&mut stream).await;
        assert!(!frame.starts_with("event: "), "{frame}");

        audit.push(r#"{"id":2}"#);
        assert!(next_frame(&mut stream).await.starts_with("event: audit\n"));
    }

    /// Losing attribution must not take the console with it. Dropping the hub
    /// closes the channel; the log stream carries on.
    #[tokio::test]
    async fn the_log_survives_the_audit_channel_closing() {
        let log = LogHub::new(10);
        let audit = LogHub::new(10);

        let (backlog, rx) = log.subscribe();
        let subscription = audit.subscribe();
        let mut stream = Box::pin(log_stream(
            backlog,
            rx,
            Some(subscription),
            Duration::from_secs(30),
        ));
        let _head = next_frame(&mut stream).await;

        drop(audit);

        // One comment frame noting the loss...
        assert_eq!(next_frame(&mut stream).await, ": audit closed\n\n");

        // ...and then the log continues, rather than the stream ending or
        // spinning on a channel that will never produce anything again.
        log.push("[12:00:02] [Server thread/INFO]: still here");
        assert_eq!(
            next_frame(&mut stream).await,
            "data: [12:00:02] [Server thread/INFO]: still here\n\n"
        );
    }

    #[tokio::test]
    async fn stream_opens_with_the_backlog_then_follows_live_lines() {
        let hub = LogHub::new(10);
        hub.push("[12:00:00] [Server thread/INFO]: Done");
        hub.push("[12:00:01] [Server thread/WARN]: Slow tick");

        let (backlog, rx) = hub.subscribe();
        let mut stream = Box::pin(log_stream(backlog, rx, None, Duration::from_secs(30)));

        // The whole replay buffer arrives as one opening frame.
        let head = next_frame(&mut stream).await;
        assert_eq!(
            head,
            "data: [12:00:00] [Server thread/INFO]: Done\n\n\
             data: [12:00:01] [Server thread/WARN]: Slow tick\n\n"
        );

        hub.push("[12:00:02] [Server thread/INFO]: Player joined");
        assert_eq!(
            next_frame(&mut stream).await,
            "data: [12:00:02] [Server thread/INFO]: Player joined\n\n"
        );
    }

    #[tokio::test]
    async fn stream_emits_a_heartbeat_while_the_log_is_quiet() {
        let hub = LogHub::new(10);
        let (backlog, rx) = hub.subscribe();
        let mut stream = Box::pin(log_stream(backlog, rx, None, Duration::from_millis(50)));

        // Empty backlog still produces an opening frame, just an empty one.
        assert_eq!(next_frame(&mut stream).await, "");
        // Then keepalives, which are comments and so ignored by EventSource.
        assert_eq!(next_frame(&mut stream).await, ": ping\n\n");
        assert_eq!(next_frame(&mut stream).await, ": ping\n\n");
    }

    #[tokio::test]
    async fn stream_reports_when_a_slow_client_falls_behind() {
        let hub = LogHub::new(4);
        let (backlog, rx) = hub.subscribe();

        // Overrun the broadcast buffer before the stream is ever polled.
        for i in 0..2000 {
            hub.push(format!("line {i}"));
        }

        let mut stream = Box::pin(log_stream(backlog, rx, None, Duration::from_secs(30)));
        assert_eq!(next_frame(&mut stream).await, "");

        let frame = next_frame(&mut stream).await;
        assert!(
            frame.starts_with(": lagged "),
            "a lagging client must be told, got {frame:?}"
        );
    }

    #[tokio::test]
    async fn stream_ends_when_the_hub_is_dropped() {
        let hub = LogHub::new(10);
        let (backlog, rx) = hub.subscribe();
        let mut stream = Box::pin(log_stream(backlog, rx, None, Duration::from_secs(30)));

        assert_eq!(next_frame(&mut stream).await, "");
        drop(hub);

        let ended = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("must not hang once the sender is gone");
        assert!(ended.is_none(), "stream should terminate, not stall");
    }

    /// Drives a real actix response so the SSE headers are pinned down. Getting
    /// these wrong fails silently in production: without `X-Accel-Buffering`,
    /// nginx buffers the stream and the console simply never updates.
    #[actix_web::test]
    async fn sse_response_carries_the_headers_proxies_need() {
        use actix_web::{test as actix_test, App};

        let hub = LogHub::new(10);
        hub.push("hello");

        let app = actix_test::init_service(App::new().route(
            "/s",
            // `Arc<LogHub>` is Clone, which an actix handler closure must be;
            // a broadcast Receiver is not, so subscribe per request.
            web::get().to(move || {
                let hub = Arc::clone(&hub);
                async move {
                    let (backlog, rx) = hub.subscribe();
                    sse_response().streaming(log_stream(backlog, rx, None, Duration::from_secs(30)))
                }
            }),
        ))
        .await;

        let resp = actix_test::call_service(
            &app,
            actix_test::TestRequest::get().uri("/s").to_request(),
        )
        .await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let headers = resp.headers();
        assert_eq!(headers.get("content-type").unwrap(), "text/event-stream");
        assert_eq!(headers.get("cache-control").unwrap(), "no-cache");
        assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    }

    #[tokio::test]
    async fn stream_escapes_newlines_embedded_in_a_log_line() {
        let hub = LogHub::new(10);
        let (backlog, rx) = hub.subscribe();
        let mut stream = Box::pin(log_stream(backlog, rx, None, Duration::from_secs(30)));
        assert_eq!(next_frame(&mut stream).await, "");

        // A crafted chat message must not be able to terminate the event early
        // and inject a frame of its own.
        hub.push("<player> hi\n\ndata: injected");
        assert_eq!(
            next_frame(&mut stream).await,
            "data: <player> hi\ndata: \ndata: data: injected\n\n"
        );
    }
}
