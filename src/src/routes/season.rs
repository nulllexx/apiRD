//! `/api/admin/season`: ending a season, and the archive records.
//!
//! Ending a season needs `season.end`; editing records needs
//! `season.archives`. Both write to the public website, so changes are only
//! accepted from the panel's own pages and every one is attributed in the
//! console audit log.

use actix_web::{web, HttpRequest, HttpResponse};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::access::perm;
use crate::console::audit::{self, Kind, Outcome};
use crate::error::AppError;
use crate::middleware::permission::Require;
use crate::routes::console::{audit_or_refuse, require_panel_request};
use crate::season::archive::{ArchiveInput, ArchiveStore};
use crate::season::end::{self, StartWhen};
use crate::season::launch;
use crate::AppState;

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

/// POST /api/admin/season/end -- start ending the season. Answers at once;
/// progress is at `/end/status`.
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

    let start_later = next.start != StartWhen::Now;
    let job = end::begin(request.season, &admin.username, start_later)
        .ok_or_else(|| AppError::Conflict("A season is already being ended".to_string()))?;
    let when = match next.start {
        StartWhen::Now => String::new(),
        StartWhen::Later(None) => " later, by hand".to_string(),
        StartWhen::Later(Some(at)) => format!(" at {}", at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    };
    let record = match audit_or_refuse(
        &state,
        &admin,
        Kind::Season,
        &format!("end season {} and start season {}{when}", request.season, next.season),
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
    let task_state = state.clone();
    let by = admin.username.clone();
    actix_web::rt::spawn(async move {
        end::run(task_state.clone(), job.clone(), request, by).await;
        let (outcome, detail) = match job.lock() {
            Ok(p) if p.state == "done" => (Outcome::Ok, p.zip_url.clone()),
            Ok(p) => (Outcome::Failed, p.error.clone()),
            Err(_) => (Outcome::Failed, None),
        };
        audit::finish(&task_state.pool, &task_state.console.audit, record, outcome, detail.as_deref()).await;
    });

    Ok(HttpResponse::Accepted().json(progress))
}

/// GET /api/admin/season/end/status -- the running job, or the last one,
/// and the new season waiting to start, if there is one.
async fn end_status(
    state: web::Data<AppState>,
    _admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    let (waiting, waiting_error) = match launch::read(&state.config.season_launch_path).await {
        Ok(w) => (w, None),
        Err(e) => (None, Some(e)),
    };
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "job": end::current(),
        "launch": waiting,
        "launch_error": waiting_error,
        "launch_starting": launch::is_starting(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleBody {
    /// When to start; `null` waits for someone to start it.
    start_at: Option<DateTime<Utc>>,
}

/// PUT /api/admin/season/launch -- change when the waiting season starts.
async fn reschedule_launch(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
    body: web::Json<ScheduleBody>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    let at = body.into_inner().start_at;
    if let Some(at) = at {
        launch::check_start_at(at, Utc::now()).map_err(AppError::BadRequest)?;
    }
    let what = match at {
        Some(at) => format!("schedule the new season's start for {}", at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        None => "unschedule the new season's start".to_string(),
    };
    let record = audit_or_refuse(&state, &admin, Kind::Season, &what, None).await?;
    let result = launch::reschedule(&state, at, &admin.username).await;
    let (outcome, detail) = match &result {
        Ok(_) => (Outcome::Ok, None),
        Err(e) => (Outcome::Failed, Some(e.as_str())),
    };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail).await;
    let saved = result.map_err(AppError::Conflict)?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "launch": saved })))
}

/// POST /api/admin/season/launch/start -- start the waiting season now.
/// Answers once the start is under way; the outcome is at `/end/status`.
async fn start_launch(
    req: HttpRequest,
    state: web::Data<AppState>,
    admin: Require<perm::SeasonEnd>,
) -> Result<HttpResponse, AppError> {
    require_panel_request(&req)?;
    if launch::is_starting() {
        return Err(AppError::Conflict("The new season is already starting".to_string()));
    }
    match launch::read(&state.config.season_launch_path).await {
        Ok(None) => return Err(AppError::Conflict("No season is waiting to start".to_string())),
        // A damaged file is exactly what Start is for.
        Ok(Some(_)) | Err(_) => {}
    }
    let worker = state.clone();
    let by = admin.username.clone();
    actix_web::rt::spawn(async move {
        if let Err(e) = launch::start(&worker, launch::Trigger::Person(by)).await {
            log::error!("season: starting the new season failed: {e}");
        }
    });
    Ok(HttpResponse::Accepted().json(serde_json::json!({ "starting": true })))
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
            .route("/launch", web::put().to(reschedule_launch))
            .route("/launch/start", web::post().to(start_launch))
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
