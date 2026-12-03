//! `/api/admin/software`: the server software (Arclight) and updating it.
//!
//! * `GET ""` -- what the server runs, the update queued for the next
//!   restart, the running or last update, and the jars kept to roll back to.
//!   Needs `console.view`, like the rest of the Console.
//! * `GET /builds` -- the official builds for the server's Minecraft version
//!   and loader, from Arclight's file server.
//! * `POST /check` -- get one build onto this server (downloaded, or a kept
//!   backup) and say what installing it would do.
//! * `POST /install` -- install it now, or at the next restart.
//! * `DELETE /pending` -- don't install the queued update after all.
//!
//! Everything but the first needs `software.update`. Changes are accepted only
//! from the panel's own pages and recorded in the console audit log (kind
//! `software`) first, refusals included; installing also needs the account's
//! password. The rules that hold regardless are in `console::software`.

use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;

use crate::access::perm;
use crate::console::audit::{self, Kind, Outcome};
use crate::console::control::{self, Phase, PowerAction, ServerState};
use crate::console::software::{self, After, Origin, Store};
use crate::error::AppError;
use crate::middleware::permission::Require;
use crate::routes::console::{audit_or_refuse, require_panel_header};
use crate::AppState;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, AppError> {
    web::block(f).await.map_err(|e| {
        log::error!("software: blocking task failed: {e}");
        AppError::Internal("The request could not be completed".to_string())
    })
}

fn panel_only(req: &HttpRequest) -> Result<(), AppError> {
    require_panel_header(req, "The server software can only be changed from the admin panel")
}

fn build_id(raw: &str) -> Result<String, AppError> {
    let sha1 = raw.trim().to_ascii_lowercase();
    if software::is_sha1(&sha1) {
        Ok(sha1)
    } else {
        Err(AppError::BadRequest("That isn't a build id".to_string()))
    }
}

/// GET /api/admin/software
async fn overview(state: web::Data<AppState>, _viewer: Require<perm::ConsoleView>) -> Result<HttpResponse, AppError> {
    let cfg = state.config.clone();
    let (current, problem, expected, backups) = blocking(move || {
        let (current, problem, expected) = software::current(&cfg);
        (current, problem, expected, Store::new(&cfg).backups_list())
    })
    .await?;
    let (pending, pending_error) = match software::read_pending(&state.config).await {
        Ok(p) => (p, None),
        Err(e) => (None, Some(e)),
    };
    let next_restart = crate::console::schedule::read(&state.config.restart_schedule_path)
        .await
        .ok()
        .and_then(|s| s.next_after(chrono::Utc::now()));
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "current": current,
        "problem": problem,
        "expected": expected,
        "pending": pending,
        "pending_error": pending_error,
        "job": software::current_job(),
        "backups": backups,
        // The next restart ends the season instead; the update waits.
        "season_end_queued": crate::season::pending::exists(&state.config.season_pending_path),
        "next_restart": next_restart,
    })))
}

/// GET /api/admin/software/builds
async fn builds(state: web::Data<AppState>, _actor: Require<perm::SoftwareUpdate>) -> Result<HttpResponse, AppError> {
    let cfg = state.config.clone();
    let (current, _, expected) = blocking(move || software::current(&cfg)).await?;
    let list = software::builds(&state.config.arclight_files_url, &expected.minecraft, &expected.loader)
        .await
        .map_err(AppError::ServiceUnavailable)?;
    let store = Store::new(&state.config);
    let current_sha1 = current.as_ref().map(|c| c.sha1.as_str());
    let builds: Vec<serde_json::Value> = list
        .iter()
        .map(|b| {
            serde_json::json!({
                "name": b.name,
                "stable": b.stable,
                "published": b.published,
                "sha1": b.sha1,
                "current": current_sha1 == Some(b.sha1.as_str()),
                "on_hand": store.find(&b.sha1).is_some(),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "minecraft": expected.minecraft,
        "loader": expected.loader,
        "builds": builds,
    })))
}

#[derive(Deserialize)]
struct CheckBody {
    sha1: String,
}

/// POST /api/admin/software/check `{"sha1"}` -- get the build onto this
/// server if it isn't already, and say what installing it would do.
async fn check(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::SoftwareUpdate>,
    body: web::Json<CheckBody>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let sha1 = build_id(&body.sha1)?;
    let store = Store::new(&state.config);
    store.check_location(&state.config).map_err(AppError::Internal)?;
    let cfg = state.config.clone();
    let (current, _, expected) = blocking(move || software::current(&cfg)).await?;
    if current.as_ref().is_some_and(|c| c.sha1 == sha1) {
        return Ok(HttpResponse::Ok().json(serde_json::json!({
            "build": current,
            "current": current,
            "origin": "current",
            "conflicts": [],
            "problem": "This is what the server runs now",
        })));
    }

    if store.find(&sha1).is_none() {
        // Only what the file server lists for this server's own Minecraft
        // version and loader is ever downloaded.
        let list = software::builds(&state.config.arclight_files_url, &expected.minecraft, &expected.loader)
            .await
            .map_err(AppError::ServiceUnavailable)?;
        let build = list.iter().find(|b| b.sha1 == sha1).ok_or_else(|| {
            AppError::NotFound(format!(
                "That isn't an Arclight build for Minecraft {} ({})",
                expected.minecraft, expected.loader
            ))
        })?;
        let record = audit_or_refuse(
            &state,
            &actor,
            Kind::Software,
            &format!("download Arclight {}", build.name),
            Some(&build.name),
        )
        .await?;
        let _guard = software::LOCK.lock().await;
        let result = software::download(&state.config.arclight_files_url, &sha1, &store.downloads()).await;
        let (outcome, detail) = match &result {
            Ok((_, info)) => (Outcome::Ok, format!("{} bytes, sha256 {}", info.size, info.sha256)),
            Err(e) => (Outcome::Failed, e.clone()),
        };
        audit::finish(&state.pool, &state.console.audit, record, outcome, Some(&detail)).await;
        result.map_err(AppError::ServiceUnavailable)?;
        let mut keep = vec![sha1.clone()];
        if let Ok(Some(p)) = software::read_pending(&state.config).await {
            keep.push(p.sha1);
        }
        let cfg = state.config.clone();
        blocking(move || Store::new(&cfg).prune(&keep.iter().map(String::as_str).collect::<Vec<_>>())).await?;
    }

    let origin = store.find(&sha1).map(|(_, o)| o);
    let cfg = state.config.clone();
    let wanted = sha1.clone();
    let checked = blocking(move || software::prepare(&cfg, &wanted)).await?;
    Ok(HttpResponse::Ok().json(match checked {
        Ok(ready) => serde_json::json!({
            "build": ready.info,
            "current": ready.current,
            "origin": origin,
            "conflicts": ready.conflicts,
            "problem": null,
        }),
        Err(problem) => {
            let info = store.find(&sha1).and_then(|(path, _)| software::inspect(&path).ok());
            serde_json::json!({
                "build": info,
                "current": current,
                "origin": origin,
                "conflicts": [],
                "problem": problem,
            })
        }
    }))
}

#[derive(Deserialize)]
struct InstallBody {
    sha1: String,
    /// `now` or `restart`.
    when: String,
    password: Option<String>,
    /// Install it even though some mods don't accept its loader version.
    #[serde(default)]
    ignore_conflicts: bool,
}

/// POST /api/admin/software/install -- install a checked build (a download or
/// a backup: the rollback) now, or at the next restart.
async fn install(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::SoftwareUpdate>,
    body: web::Json<InstallBody>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let body = body.into_inner();
    let sha1 = build_id(&body.sha1)?;
    let now = match body.when.as_str() {
        "now" => true,
        "restart" => false,
        _ => return Err(AppError::BadRequest("`when` must be \"now\" or \"restart\"".to_string())),
    };
    // What it is, for the audit entry. Nothing is changed by this.
    let cfg = state.config.clone();
    let wanted = sha1.clone();
    let ready = blocking(move || software::prepare(&cfg, &wanted)).await?.map_err(AppError::Conflict)?;
    let version = ready.info.version.clone();
    let rollback = Store::new(&state.config).find(&sha1).is_some_and(|(_, o)| o == Origin::Backup);
    let command = match (now, rollback) {
        (true, false) => format!("install Arclight {version} now"),
        (true, true) => format!("roll back to Arclight {version} now"),
        (false, false) => format!("queue Arclight {version} for the next restart"),
        (false, true) => format!("queue a rollback to Arclight {version} for the next restart"),
    };
    let record = audit_or_refuse(&state, &actor, Kind::Software, &command, Some(&version)).await?;

    let accepted: Result<Option<software::Job>, AppError> = async {
        let (hash,): (String,) = sqlx::query_as("SELECT password_hash FROM users WHERE id = ?")
            .bind(&actor.id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| AppError::Unauthorized("Unknown account".to_string()))?;
        crate::routes::oauth_google::confirm_password(&hash, body.password.as_deref())?;
        if !ready.conflicts.is_empty() && !body.ignore_conflicts {
            let names: Vec<&str> = ready.conflicts.iter().map(|c| c.name.as_str()).collect();
            return Err(AppError::Conflict(format!(
                "{} don't accept {} {}",
                names.join(", "),
                ready.info.loader,
                ready.info.loader_version.as_deref().unwrap_or("?")
            )));
        }
        if crate::season::end::is_running() {
            return Err(AppError::Conflict("A season is being ended; update once that has finished".to_string()));
        }
        if software::is_running() {
            return Err(AppError::Conflict("The server software is already being updated".to_string()));
        }
        let queued = software::read_pending(&state.config).await.map_err(AppError::Internal)?;
        if !now {
            if let Some(p) = queued {
                return Err(AppError::Conflict(format!(
                    "Arclight {} is already queued for the next restart; cancel it first",
                    p.version
                )));
            }
            let pending = software::Pending {
                sha1: sha1.clone(),
                version: version.clone(),
                loader_version: ready.info.loader_version.clone(),
                ignore_conflicts: body.ignore_conflicts,
                queued_by: actor.username.clone(),
                queued_at: chrono::Utc::now(),
            };
            software::write_pending(&state.config, &pending).await.map_err(AppError::Internal)?;
            return Ok(None);
        }
        if let Some(p) = queued {
            if p.sha1 != sha1 {
                return Err(AppError::Conflict(format!(
                    "Arclight {} is queued for the next restart; cancel it first",
                    p.version
                )));
            }
        }
        let job = software::begin(&version, &actor.username)
            .ok_or_else(|| AppError::Conflict("The server software is already being updated".to_string()))?;
        // Installing it now is what was queued.
        if let Err(e) = software::clear_pending(&state.config).await {
            software::abandon(&job, format!("The queued update couldn't be taken off the queue ({e})"));
            return Err(AppError::Internal("The queued update couldn't be taken off the queue".to_string()));
        }
        Ok(Some(job))
    }
    .await;

    match accepted {
        Err(e) => {
            audit::finish(&state.pool, &state.console.audit, record, Outcome::Failed, Some(&e.to_string())).await;
            Err(e)
        }
        Ok(None) => {
            audit::finish(&state.pool, &state.console.audit, record, Outcome::Ok, None).await;
            log::info!("software: {} queued Arclight {version} for the next restart", actor.username);
            let pending = software::read_pending(&state.config).await.ok().flatten();
            Ok(HttpResponse::Ok().json(serde_json::json!({ "pending": pending })))
        }
        Ok(Some(job)) => {
            log::info!("software: {} is installing Arclight {version}", actor.username);
            let progress = job.lock().map(|p| p.clone()).map_err(|_| AppError::Internal("Job state lost".into()))?;
            spawn_job(&state, job, sha1, body.ignore_conflicts, After::AsItWas, record, None);
            Ok(HttpResponse::Accepted().json(serde_json::json!({ "job": progress })))
        }
    }
}

/// DELETE /api/admin/software/pending
async fn cancel_pending(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::SoftwareUpdate>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    if !software::pending_exists(&state.config) {
        return Err(AppError::Conflict("No software update is queued".to_string()));
    }
    let version = match software::read_pending(&state.config).await {
        Ok(Some(p)) => p.version,
        _ => "(unreadable)".to_string(),
    };
    let record = audit_or_refuse(
        &state,
        &actor,
        Kind::Software,
        &format!("cancel the queued update to Arclight {version}"),
        Some(&version),
    )
    .await?;
    let cleared = software::clear_pending(&state.config).await.map_err(|e| e.to_string());
    audit::settle(&state.pool, &state.console.audit, record, cleared).await.map_err(|e| {
        log::error!("software: couldn't cancel the queued update: {e}");
        AppError::Internal("The queued update couldn't be cancelled".to_string())
    })?;
    log::info!("software: {} cancelled the queued update to Arclight {version}", actor.username);
    Ok(HttpResponse::Ok().json(serde_json::json!({ "pending": null })))
}

/// Run an update in the background. `record` is its audit entry, finished
/// with it; `power_job`, if the update is standing in for a power action, is
/// settled with it too.
fn spawn_job(
    state: &web::Data<AppState>,
    job: software::Job,
    sha1: String,
    ignore_conflicts: bool,
    after: After,
    record: audit::Record,
    power_job: Option<String>,
) {
    let task_state = state.clone();
    actix_web::rt::spawn(async move {
        let result = software::run(task_state.clone(), job.clone(), sha1, ignore_conflicts, after).await;
        let warning = job.lock().ok().and_then(|p| p.warning.clone());
        if let Some(id) = power_job {
            let error = result.as_ref().err().cloned();
            task_state.power_jobs.update(&id, |t| {
                t.phase = if error.is_some() { Phase::Failed } else { Phase::Done };
                t.error = error;
            });
        }
        let (outcome, detail) = match &result {
            Ok(()) => (Outcome::Ok, warning),
            Err(e) => (Outcome::Failed, Some(e.clone())),
        };
        audit::finish(&task_state.pool, &task_state.console.audit, record, outcome, detail.as_deref()).await;
    });
}

/// Called for every power action after a queued season end has had its turn:
/// if a software update is queued, this action installs it. Restart (or
/// Start, while the server is stopped) installs it and starts the server;
/// Stop installs it and leaves the server down. Returns the power job to
/// follow, or `None` to carry on as usual.
pub(crate) async fn install_queued(
    state: &web::Data<AppState>,
    username: &str,
    action: PowerAction,
) -> Result<Option<(String, Phase)>, AppError> {
    let queued = match software::read_pending(&state.config).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(None),
        // Never blocks a restart: the update just doesn't happen with it.
        Err(e) => {
            log::error!("software: {e}; this {} goes ahead without updating", action.as_str());
            return Ok(None);
        }
    };
    if action == PowerAction::Start && control::status(&state.config.control_dir).await != ServerState::Stopped {
        // Starting a running server does nothing, and mustn't update it.
        return Ok(None);
    }
    let after = if action == PowerAction::Stop { After::LeaveStopped } else { After::Start };
    let job = software::begin(&queued.version, &queued.queued_by)
        .ok_or_else(|| AppError::Conflict("The server software is already being updated".to_string()))?;

    // Off the queue before anything runs, so a failure is reported once
    // rather than tried again at every restart.
    if let Err(e) = software::clear_pending(&state.config).await {
        software::abandon(&job, format!("The queued update couldn't be taken off the queue ({e})"));
        return Err(AppError::Internal("The queued software update couldn't be started".to_string()));
    }
    let command = format!(
        "install Arclight {} ({}, queued by {})",
        queued.version,
        action.as_str(),
        queued.queued_by
    );
    let record = match audit::begin(&state.pool, username, Kind::Software, &command, Some(&queued.version)).await {
        Ok(r) => r,
        Err(e) => {
            log::error!("software: refusing to update unrecorded: {e}");
            if let Err(w) = software::write_pending(&state.config, &queued).await {
                log::error!("software: and couldn't put the queued update back: {w}");
            }
            software::abandon(&job, "It couldn't be recorded in the audit log".to_string());
            return Err(AppError::Internal(
                "The action was not run: it could not be recorded in the audit log".to_string(),
            ));
        }
    };
    let power_job = state.power_jobs.open(action, Phase::Queued);
    let version = queued.version.clone();
    state.power_jobs.update(&power_job, |t| t.software_update = Some(version));
    log::info!("software: {username}'s {} installs Arclight {}", action.as_str(), queued.version);
    spawn_job(state, job, queued.sha1, queued.ignore_conflicts, after, record, Some(power_job.clone()));
    Ok(Some((power_job, Phase::Queued)))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/admin/software")
            .route("", web::get().to(overview))
            .route("/builds", web::get().to(builds))
            .route("/check", web::post().to(check))
            .route("/install", web::post().to(install))
            .route("/pending", web::delete().to(cancel_pending)),
    );
}
