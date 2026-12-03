//! `/api/admin/season`: ending a season, and the archive records.
//!
//! Ending a season needs `season.end`; editing records needs
//! `season.archives`. Both write to the public website, so changes are only
//! accepted from the panel's own pages and every one is attributed in the
//! console audit log.

use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;

use crate::access::perm;
use crate::console::audit::{self, Kind, Outcome};
use crate::console::control::{self, Phase, PowerAction, ServerState};
use crate::error::AppError;
use crate::middleware::permission::Require;
use crate::routes::console::{audit_or_refuse, queue_power_action, require_panel_request};
use crate::season::archive::{ArchiveInput, ArchiveStore};
use crate::season::end;
use crate::season::next_mods;
use crate::season::pending;
use crate::AppState;

/// The season job slot is taken: said in the words of the job in it.
fn busy() -> AppError {
    AppError::Conflict(end::busy_reason().unwrap_or("A season job is running").to_string())
}

fn store(state: &AppState) -> ArchiveStore {
    ArchiveStore::new(&state.config.archives_dir, &state.config.seasons_path)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, AppError> {
    web::block(f).await.map_err(|e| {
        log::error!("season: blocking task failed: {e}");
        AppError::Internal("The request could not be completed".to_string())
    })
}

/// GET /api/admin/season/current -- what ending the season now would do.
async fn current(
    state: web::Data<AppState>,
    _admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    let cfg = state.config.clone();
    let plan = blocking(move || end::plan(&cfg)).await?.map_err(AppError::Conflict)?;
    Ok(HttpResponse::Ok().json(plan))
}

/// GET /api/season/current -- the season being played now, for the public
/// website. Read from the same `season.json` as `/admin/season/current`, but
/// only the number and theme: no permission needed.
pub(crate) async fn public_current(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let path = state.config.season_info_path.clone();
    let info = blocking(move || end::read_season_info(&path))
        .await?
        .map_err(|e| {
            log::warn!("season: public current: {e}");
            AppError::Internal("The current season is not available".to_string())
        })?;
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "public, max-age=60"))
        .json(serde_json::json!({ "season": info.season, "theme": info.theme })))
}

/// Run the end-season job in the background. `record` is its audit entry,
/// finished with it; `power_job`, if the job is standing in for a power
/// action, is settled with it too.
fn spawn_end_job(
    state: &web::Data<AppState>,
    job: end::Job,
    request: end::EndRequest,
    by: String,
    leave_stopped: bool,
    rearchive: bool,
    record: audit::Record,
    power_job: Option<String>,
) {
    let task_state = state.clone();
    actix_web::rt::spawn(async move {
        end::run(task_state.clone(), job.clone(), request, by, leave_stopped, rearchive).await;
        let (outcome, detail) = match job.lock() {
            Ok(p) if p.state == "done" => (Outcome::Ok, p.zip_url.clone()),
            Ok(p) => (Outcome::Failed, p.error.clone()),
            Err(_) => (Outcome::Failed, None),
        };
        if let Some(id) = power_job {
            let failed = outcome == Outcome::Failed;
            let error = detail.clone();
            task_state.power_jobs.update(&id, |t| {
                t.phase = if failed { Phase::Failed } else { Phase::Done };
                if failed {
                    t.error = error.or_else(|| Some("Ending the season failed".to_string()));
                }
            });
        }
        audit::finish(&task_state.pool, &task_state.console.audit, record, outcome, detail.as_deref()).await;
    });
}

/// Archive the world early in the background, leaving the server running
/// (see [`end::run_archive`]). `record` is its audit entry.
fn spawn_archive_job(state: &web::Data<AppState>, job: end::Job, request: end::EndRequest, by: String, replace: bool, record: audit::Record) {
    let task_state = state.clone();
    actix_web::rt::spawn(async move {
        end::run_archive(task_state.clone(), job.clone(), request, by, replace).await;
        let (outcome, detail) = match job.lock() {
            Ok(p) if p.state == "done" => (Outcome::Ok, p.zip_url.clone()),
            Ok(p) => (Outcome::Failed, p.error.clone()),
            Err(_) => (Outcome::Failed, None),
        };
        audit::finish(&task_state.pool, &task_state.console.audit, record, outcome, detail.as_deref()).await;
    });
}

/// Start archiving the queued season's world now, if it can be. Returns the
/// job, or why it wasn't started. Never fails the request it is part of.
async fn start_early_archive(
    state: &web::Data<AppState>,
    username: &str,
    queued: &pending::Pending,
) -> Result<end::Progress, String> {
    if let Some(why) = end::early_archive_blocker(state).await {
        return Err(why);
    }
    let season = queued.request.season;
    let job = end::begin_archive(season, username).ok_or_else(|| "A season job is already running".to_string())?;
    let replace = queued.archived.is_some();
    let command = format!(
        "{} season {} now; its end is queued for the next restart",
        if replace { "archive again" } else { "archive" },
        season
    );
    let record = match audit::begin(&state.pool, username, Kind::Season, &command, None).await {
        Ok(record) => record,
        Err(e) => {
            log::error!("season: refusing to archive unrecorded: {e}");
            end::abandon(&job, "It couldn't be recorded in the audit log".to_string());
            return Err("The archive couldn't be recorded in the audit log, so it wasn't started".to_string());
        }
    };
    let progress = job.lock().map(|p| p.clone()).map_err(|_| "Job state lost".to_string())?;
    spawn_archive_job(state, job, queued.request.clone(), username.to_string(), replace, record);
    Ok(progress)
}

/// POST /api/admin/season/end -- end the season now (answers at once;
/// progress is at `/end/status`), or with `at_next_restart`, queue it for the
/// next restart and leave the server alone.
async fn end_season(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
    body: web::Json<end::EndRequest>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let request = body.into_inner();

    // Everything that can be checked before anything long starts.
    let next = request.validate().map_err(AppError::BadRequest)?;
    if crate::console::software::is_running() {
        return Err(AppError::Conflict(
            "The server software is being updated; end the season once that has finished".to_string(),
        ));
    }
    if crate::season::apply::pending_exists(&state.config) {
        return Err(AppError::Conflict(
            "Applying the staged mods and plugins is queued for the next restart. Cancel that first (Mods & \
             plugins): ending the season installs them anyway."
                .to_string(),
        ));
    }
    let pending_path = state.config.season_pending_path.clone();

    // Held until the end is queued or its job has claimed the slot: from then
    // on the staged mods are frozen, so the ones checked here are the ones
    // installed.
    let _staging = next_mods::LOCK.lock().await;
    let cfg = state.config.clone();
    let staged = blocking(move || next_mods::Staging::new(&cfg).summary(&cfg).map_err(|e| e.to_string())).await?;
    end::check_mods_version(&request, staged.as_ref().map_err(String::as_str)).map_err(AppError::Conflict)?;

    if request.at_next_restart {
        // Checked now so a problem is found while someone is looking, not at
        // 4 a.m.; the job checks all of it again when it runs.
        let cfg = state.config.clone();
        let plan = blocking(move || end::plan(&cfg)).await?.map_err(AppError::Conflict)?;
        if plan.season != request.season {
            return Err(AppError::Conflict(format!(
                "ServerSideUtils now reports season {}, not {}. Reopen the dialog to check the details.",
                plan.season, request.season
            )));
        }
        if plan.zip_exists || plan.record_exists {
            return Err(AppError::Conflict(format!("Season {} has already been archived", plan.season)));
        }
        if plan.queued {
            return Err(AppError::Conflict(format!("Season {}'s end is already queued for the next restart", plan.season)));
        }
        if end::is_running() {
            return Err(busy());
        }
        let record = audit_or_refuse(
            &state,
            &admin,
            Kind::Season,
            &format!("queue the end of season {} for the next restart (season {} follows)", request.season, next.season),
            None,
        )
        .await?;
        let queued = pending::Pending {
            request,
            queued_by: admin.username.clone(),
            queued_at: chrono::Utc::now(),
            archived: None,
        };
        let written = pending::write(&pending_path, &queued).await.map_err(|e| e.to_string());
        audit::settle(&state.pool, &state.console.audit, record, written).await.map_err(|e| {
            log::error!("season: couldn't queue the season end: {e}");
            AppError::Internal("The season end couldn't be queued".to_string())
        })?;
        log::info!("season: {} queued the end of season {} for the next restart", admin.username, queued.request.season);
        // The world is archived now, with the server left running; the
        // restart replaces it with the final world.
        let (job, archive_skipped) = match start_early_archive(&state, &admin.username, &queued).await {
            Ok(job) => (Some(job), None),
            Err(why) => (None, Some(why)),
        };
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "pending": queued,
            "job": job,
            "archive_skipped": archive_skipped,
        })));
    }

    if pending::exists(&pending_path) {
        return Err(AppError::Conflict(
            "This season's end is already queued for the next restart. Cancel it, or restart now.".to_string(),
        ));
    }
    let job = end::begin(request.season, &admin.username, false).ok_or_else(busy)?;
    let record = match audit_or_refuse(
        &state,
        &admin,
        Kind::Season,
        &format!("end season {} and start season {}", request.season, next.season),
        None,
    )
    .await
    {
        Ok(record) => record,
        Err(e) => {
            // Nothing ran; free the slot so it can be tried again.
            end::abandon(&job, e.to_string());
            return Err(e);
        }
    };
    log::info!("season: {} is ending season {}", admin.username, request.season);

    let progress = job.lock().map(|p| p.clone()).map_err(|_| AppError::Internal("Job state lost".into()))?;
    spawn_end_job(&state, job, request, admin.username.clone(), false, false, record, None);
    Ok(HttpResponse::Accepted().json(progress))
}

/// Called for every power action: if a season end is queued, this action is
/// it. Restart (or Start, while the server is stopped) runs the job and
/// comes up on the new season; Stop runs it and leaves the server down.
/// Returns the power job to follow, or `None` to carry on as usual.
pub(crate) async fn end_queued_season(
    state: &web::Data<AppState>,
    username: &str,
    action: PowerAction,
) -> Result<Option<(String, Phase)>, AppError> {
    let path = &state.config.season_pending_path;
    let queued = match pending::read(path).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(None),
        // Never blocks a restart: the season just doesn't end with it.
        Err(e) => {
            log::error!("season: {e}; this {} goes ahead without ending the season", action.as_str());
            return Ok(None);
        }
    };
    if action == PowerAction::Start && control::status(&state.config.control_dir).await != ServerState::Stopped {
        // Starting a running server does nothing, and mustn't end the season.
        return Ok(None);
    }
    let leave_stopped = action == PowerAction::Stop;
    let rearchive = queued.archived.is_some();
    let request = queued.request.clone();
    let job = end::begin(request.season, &queued.queued_by, leave_stopped).ok_or_else(busy)?;

    // Off the queue before anything runs, so a failure is reported once in
    // the Archives view rather than tried again at every restart.
    if let Err(e) = pending::clear(path).await {
        end::abandon(&job, format!("The queued season end couldn't be taken off the queue ({e})"));
        return Err(AppError::Internal("The queued season end couldn't be started".to_string()));
    }
    let command = format!(
        "end season {} and start season {} ({}, queued by {})",
        request.season,
        request.next_season,
        action.as_str(),
        queued.queued_by
    );
    let record = match audit::begin(&state.pool, username, Kind::Season, &command, None).await {
        Ok(r) => r,
        Err(e) => {
            log::error!("season: refusing to end the season unrecorded: {e}");
            if let Err(w) = pending::write(path, &queued).await {
                log::error!("season: and couldn't put the queued season end back: {w}");
            }
            end::abandon(&job, "It couldn't be recorded in the audit log".to_string());
            return Err(AppError::Internal(
                "The action was not run: it could not be recorded in the audit log".to_string(),
            ));
        }
    };
    let power_job = state.power_jobs.open(action, Phase::Queued);
    let season = request.season;
    state.power_jobs.update(&power_job, |t| t.season_end = Some(season));
    log::info!("season: {username}'s {} ends season {season}", action.as_str());
    spawn_end_job(state, job, request, queued.queued_by, leave_stopped, rearchive, record, Some(power_job.clone()));
    Ok(Some((power_job, Phase::Queued)))
}

/// GET /api/admin/season/end/status -- the running job, or the last one; the
/// season end queued for the next restart, if any; and when that is.
async fn end_status(
    state: web::Data<AppState>,
    _admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    let (queued, queued_error) = match pending::read(&state.config.season_pending_path).await {
        Ok(p) => (p, None),
        Err(e) => (None, Some(e)),
    };
    let next_restart = crate::console::schedule::read(&state.config.restart_schedule_path)
        .await
        .ok()
        .and_then(|s| s.next_after(chrono::Utc::now()));
    Ok(HttpResponse::Ok().json(serde_json::json!({
        // Applying mods shares the job slot; it is followed in Mods & plugins.
        "job": end::current().filter(|p| !p.kind.starts_with("mods")),
        "pending": queued,
        "pending_error": queued_error,
        "next_restart": next_restart,
    })))
}

/// DELETE /api/admin/season/pending -- don't end the season at the next
/// restart after all.
async fn cancel_pending(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let path = state.config.season_pending_path.clone();
    if !pending::exists(&path) {
        return Err(AppError::Conflict("No season end is queued".to_string()));
    }
    if end::is_running() {
        return Err(AppError::Conflict("The world is being archived; try again once that has finished".to_string()));
    }
    // An early archive goes with it: the season isn't over after all.
    let early = pending::read(&path).await.ok().flatten().filter(|p| p.archived.is_some()).map(|p| p.request.season);
    let command = match early {
        Some(season) => format!("cancel the season end queued for the next restart, removing season {season}'s early archive"),
        None => "cancel the season end queued for the next restart".to_string(),
    };
    let record = audit_or_refuse(&state, &admin, Kind::Season, &command, None).await?;
    let cleared = async {
        if let Some(season) = early {
            let store = store(&state);
            blocking(move || store.remove_early(season))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("the early archive couldn't be removed ({e})"))?;
        }
        pending::clear(&path).await.map_err(|e| e.to_string())
    }
    .await;
    audit::settle(&state.pool, &state.console.audit, record, cleared).await.map_err(|e| {
        log::error!("season: couldn't cancel the queued season end: {e}");
        AppError::Internal("The queued season end couldn't be cancelled".to_string())
    })?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "pending": null })))
}

/// POST /api/admin/season/pending/restart -- restart now, which ends the
/// queued season. The same restart as the Console's button.
async fn restart_pending(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    if !pending::exists(&state.config.season_pending_path) {
        return Err(AppError::Conflict("No season end is queued".to_string()));
    }
    let (job, phase) = queue_power_action(&state, &admin.username, PowerAction::Restart).await?;
    Ok(HttpResponse::Accepted().json(serde_json::json!({ "job": job, "phase": phase.as_str() })))
}

/// POST /api/admin/season/pending/archive -- archive the queued season's
/// world now (or again), leaving the server running.
async fn archive_pending(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let queued = pending::read(&state.config.season_pending_path)
        .await
        .map_err(AppError::Conflict)?
        .ok_or_else(|| AppError::Conflict("No season end is queued".to_string()))?;
    if end::is_running() {
        return Err(AppError::Conflict("A season job is already running".to_string()));
    }
    let job = start_early_archive(&state, &admin.username, &queued).await.map_err(AppError::Conflict)?;
    Ok(HttpResponse::Accepted().json(job))
}

/// GET /api/admin/season/archives
pub(crate) async fn list_archives(
    state: web::Data<AppState>,
    _admin: Require<perm::SeasonArchives>,
) -> Result<HttpResponse, AppError> {
    let store = store(&state);
    let listed = blocking(move || store.list()).await??;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "archives": listed })))
}

/// GET /api/admin/season/archives/{season}
pub(crate) async fn get_archive(
    state: web::Data<AppState>,
    _admin: Require<perm::SeasonArchives>,
    path: web::Path<u32>,
) -> Result<HttpResponse, AppError> {
    let season = path.into_inner();
    let store = store(&state);
    let found = blocking(move || store.read(season)).await??;
    let (archive, version) =
        found.ok_or_else(|| AppError::NotFound("No archive record for that season".to_string()))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "archive": archive, "version": version })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveBody {
    archive: ArchiveInput,
    /// The version the editor loaded; absent when creating.
    version: Option<String>,
}

#[derive(Deserialize)]
struct SaveQuery {
    #[serde(default)]
    create: bool,
}

/// PUT /api/admin/season/archives/{season}?create= -- create or edit a record.
async fn save_archive(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonArchives>,
    path: web::Path<u32>,
    query: web::Query<SaveQuery>,
    body: web::Json<SaveBody>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let season = path.into_inner();
    let SaveBody { archive, version } = body.into_inner();
    if archive.season != season {
        return Err(AppError::BadRequest(
            "The season in the record doesn't match the one being saved".to_string(),
        ));
    }
    let create = query.create;
    let verb = if create { "create" } else { "edit" };
    let target = format!("archives/Season_{season}.json");
    let record = audit_or_refuse(
        &state,
        &admin,
        Kind::Season,
        &format!("{verb} archive Season_{season}.json"),
        Some(&target),
    )
    .await?;

    let store = store(&state);
    let by = admin.username.clone();
    let result = blocking(move || store.save(&archive, version.as_deref(), create, &by))
        .await
        .and_then(|r| r.map_err(AppError::from));
    let (outcome, detail) = match &result {
        Ok(_) => (Outcome::Ok, None),
        Err(e) => (Outcome::Failed, Some(e.to_string())),
    };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;

    let saved = result?;
    let store = self::store(&state);
    let version = blocking(move || store.read(season)).await??.map(|(_, v)| v);
    Ok(HttpResponse::Ok().json(serde_json::json!({ "archive": saved, "version": version })))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.route("/season/current", web::get().to(public_current));
    cfg.service(
        web::scope("/admin/season")
            .route("/current", web::get().to(current))
            .route("/end", web::post().to(end_season))
            .route("/end/status", web::get().to(end_status))
            .route("/pending", web::delete().to(cancel_pending))
            .route("/pending/restart", web::post().to(restart_pending))
            .route("/pending/archive", web::post().to(archive_pending))
            .route("/archives", web::get().to(list_archives))
            // One resource for both methods: a second one on the same path
            // would never be reached, the first answering 405 instead.
            .service(
                web::resource("/archives/{season}")
                    .app_data(web::JsonConfig::default().limit(1024 * 1024))
                    .route(web::get().to(get_archive))
                    .route(web::put().to(save_archive)),
            ),
    );
}
