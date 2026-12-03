//! Mods and plugins.
//!
//! * `/api/season/mods*` -- public: the mods players need this season, each
//!   jar, and all of them as one zip. See `season::client_mods`.
//! * `/api/admin/mods*` -- the next season's staged mods and plugins
//!   (`mods.upload`), and staff's say on which mods players need. Viewing
//!   needs `mods.upload` or `season.end`, since End season shows what it will
//!   install. See `season::next_mods`.
//! * Client-only mods (`season::client_only`): uploaded to
//!   `/api/admin/mods/staged/client` -- under `staged/` only so it shares
//!   nginx's large-upload location -- and removed at `/api/admin/mods/client/
//!   {file}`. They apply straight away, so a queued season end doesn't freeze
//!   them.
//!
//! Every change is accepted only from the panel's own pages and recorded in
//! the console audit log first, refusals included. Uploading a jar also needs
//! the account's password.

use actix_files::NamedFile;
use actix_web::http::header::{self, ContentDisposition, DispositionParam, DispositionType};
use actix_web::{web, HttpRequest, HttpResponse};
use futures_util::StreamExt;
use serde::Deserialize;

use crate::access::{perm, Permission};
use crate::console::audit::{self, Kind, Outcome};
use crate::error::AppError;
use crate::middleware::permission::{Principal, Require};
use crate::routes::console::{audit_or_refuse, require_panel_header};
use crate::season::client_mods::{self, open_regular};
use crate::season::client_only::{self, ClientOnly};
use crate::season::mods::Side;
use crate::season::next_mods::{self, base_name, check_jar_name, Kind as JarKind, Staging, LOCK};
use crate::season::{end, pending};
use crate::AppState;

/// Bytes held in memory before they are written out.
const FLUSH_AT: usize = 4 * 1024 * 1024;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, AppError> {
    web::block(f).await.map_err(|e| {
        log::error!("mods: blocking task failed: {e}");
        AppError::Internal("The request could not be completed".to_string())
    })
}

fn unavailable(e: String) -> AppError {
    log::error!("mods: {e}");
    AppError::Internal("The mod list is not available right now".to_string())
}

fn panel_only(req: &HttpRequest) -> Result<(), AppError> {
    require_panel_header(req, "Mods and plugins can only be changed from the admin panel")
}

/// Why the staged mods can't be changed right now: once a season end is
/// queued or running, what it installs is what was reviewed.
fn frozen(state: &AppState) -> Option<String> {
    if end::is_running() {
        Some("A season is being ended; the next season's mods can be changed once it finishes".to_string())
    } else if pending::exists(&state.config.season_pending_path) {
        Some(
            "A season end is queued for the next restart, so the mods it installs are fixed. Cancel it \
             (Archives → Don't end the season) to change them."
                .to_string(),
        )
    } else {
        None
    }
}

fn kind_of(raw: &str) -> Result<JarKind, AppError> {
    JarKind::parse(raw).ok_or_else(|| AppError::NotFound("Expected mods or plugins".to_string()))
}

// --------------------------------------------------------------- public

/// GET /api/season/mods -- what to download to play this season.
async fn public_list(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let cfg = state.config.clone();
    let list = blocking(move || client_mods::public_list(&cfg)).await?.map_err(unavailable)?;
    Ok(HttpResponse::Ok().insert_header(("Cache-Control", "public, max-age=60")).json(list))
}

fn attachment(req: &HttpRequest, file: std::fs::File, path: &std::path::Path, name: &str, mime: &str) -> Result<HttpResponse, AppError> {
    let named = NamedFile::from_file(file, path)
        .map_err(|e| unavailable(format!("serving {}: {e}", path.display())))?
        .set_content_type(mime.parse().unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM))
        .set_content_disposition(ContentDisposition {
            disposition: DispositionType::Attachment,
            parameters: vec![DispositionParam::Filename(name.to_string())],
        });
    let mut resp = named.into_response(req);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("public, max-age=300"));
    resp.headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    Ok(resp)
}

/// GET /api/season/mods/files/{file} -- one jar, if players need it.
async fn public_file(req: HttpRequest, state: web::Data<AppState>, path: web::Path<String>) -> Result<HttpResponse, AppError> {
    let name = path.into_inner();
    let cfg = state.config.clone();
    let wanted = name.clone();
    let found = blocking(move || -> Result<_, String> {
        let Some(path) = client_mods::required_file(&cfg, &wanted)? else { return Ok(None) };
        Ok(open_regular(&path).ok().map(|f| (f, path)))
    })
    .await?
    .map_err(unavailable)?;
    let (file, path) = found.ok_or_else(|| AppError::NotFound("That mod isn't on this season's list".to_string()))?;
    attachment(&req, file, &path, &name, "application/java-archive")
}

/// GET /api/season/mods/bundle.zip -- every jar players need, in one zip.
async fn public_bundle(req: HttpRequest, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let cfg = state.config.clone();
    let built = blocking(move || -> Result<_, String> {
        let path = client_mods::bundle(&cfg)?;
        let file = open_regular(&path).map_err(|e| format!("opening {}: {e}", path.display()))?;
        let season = end::read_season_info(&cfg.season_info_path).ok().map(|i| i.season);
        Ok((file, path, season))
    })
    .await?;
    let (file, path, season) = match built {
        Ok(found) => found,
        Err(e) if e.starts_with("No mods") => return Err(AppError::NotFound(e)),
        Err(e) => return Err(unavailable(e)),
    };
    let name = match season {
        Some(n) => format!("Season_{n}_mods.zip"),
        None => "mods.zip".to_string(),
    };
    attachment(&req, file, &path, &name, "application/zip")
}

// --------------------------------------------------------------- staff

async fn overview_json(state: &AppState, can_change: bool) -> Result<serde_json::Value, AppError> {
    let cfg = state.config.clone();
    let (overview, sides, client_only) = blocking(move || {
        let overview = Staging::new(&cfg).overview(&cfg);
        (overview, client_mods::current(&cfg), ClientOnly::new(&cfg).list(&cfg))
    })
    .await?;
    let (current, staged) = overview?;
    let (sides, sides_error) = match sides {
        Ok(s) => (s, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    Ok(serde_json::json!({
        "current": current,
        "staged": staged,
        "sides": sides,
        "sides_error": sides_error,
        "client_only": client_only,
        "frozen": frozen(state),
        "can_change": can_change,
        "limits": {
            "max_jar_bytes": next_mods::MAX_JAR_BYTES,
            "max_staged": next_mods::MAX_STAGED,
            "max_client_only": client_only::MAX_CLIENT_ONLY,
        },
    }))
}

/// GET /api/admin/mods -- the server's mods and plugins, who needs each mod,
/// and what is staged for the next season.
async fn overview(state: web::Data<AppState>, actor: Principal) -> Result<HttpResponse, AppError> {
    if !actor.has(Permission::ModsUpload) && !actor.has(Permission::SeasonEnd) {
        return Err(AppError::Forbidden("Missing permission: mods.upload".to_string()));
    }
    Ok(HttpResponse::Ok().json(overview_json(&state, actor.has(Permission::ModsUpload)).await?))
}

/// Read an upload's multipart body: `password` (the account's own), then
/// `file`, received into the staging area's incoming folder.
async fn receive_upload(
    state: &AppState,
    payload: &mut actix_multipart::Multipart,
) -> Result<(Option<String>, String, next_mods::Incoming), AppError> {
    let staging = Staging::new(&state.config);
    let mut password: Option<String> = None;
    let mut received: Option<(String, next_mods::Incoming)> = None;

    while let Some(field) = payload.next().await {
        let mut field = field.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
        let (name, filename) = match field.content_disposition() {
            Some(cd) => (cd.get_name().map(str::to_string), cd.get_filename().map(str::to_string)),
            None => (None, None),
        };
        match (name.as_deref(), filename) {
            (Some("password"), None) if password.is_none() => {
                let mut text = Vec::new();
                while let Some(chunk) = field.next().await {
                    let chunk = chunk.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
                    if text.len() + chunk.len() > 1024 {
                        return Err(AppError::BadRequest("That password is too long".to_string()));
                    }
                    text.extend_from_slice(&chunk);
                }
                password = Some(String::from_utf8(text).map_err(|_| AppError::BadRequest("Malformed password".to_string()))?);
            }
            (Some("file"), Some(sent)) if received.is_none() => {
                let file = base_name(&sent).to_string();
                // Before anything is written, and before the audit entry, so
                // what gets recorded is a name that passed.
                check_jar_name(&file)?;
                let mut incoming = staging.receive(&state.config)?;
                let mut buffer: Vec<u8> = Vec::with_capacity(FLUSH_AT);
                while let Some(chunk) = field.next().await {
                    let chunk = chunk.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
                    if incoming.size() + (buffer.len() + chunk.len()) as u64 > next_mods::MAX_JAR_BYTES {
                        return Err(AppError::PayloadTooLarge(format!(
                            "A jar can be at most {} MiB",
                            next_mods::MAX_JAR_BYTES / (1024 * 1024)
                        )));
                    }
                    buffer.extend_from_slice(&chunk);
                    if buffer.len() >= FLUSH_AT {
                        let full = std::mem::replace(&mut buffer, Vec::with_capacity(FLUSH_AT));
                        incoming = blocking(move || {
                            let mut incoming = incoming;
                            incoming.write(&full).map(|_| incoming)
                        })
                        .await??;
                    }
                }
                incoming = blocking(move || {
                    let mut incoming = incoming;
                    incoming.write(&buffer).map(|_| incoming)
                })
                .await??;
                received = Some((file, incoming));
            }
            _ => {
                // Anything else is drained and ignored.
                while let Some(chunk) = field.next().await {
                    chunk.map_err(|e| AppError::BadRequest(format!("Malformed upload: {e}")))?;
                }
            }
        }
    }
    let (file, incoming) = received.ok_or_else(|| AppError::BadRequest("No jar was sent".to_string()))?;
    Ok((password, file, incoming))
}

/// The account's own password, checked again for an upload.
async fn confirm_password(state: &AppState, actor: &Principal, password: Option<&str>) -> Result<(), AppError> {
    let (hash,): (String,) = sqlx::query_as("SELECT password_hash FROM users WHERE id = ?")
        .bind(&actor.id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::Unauthorized("Unknown account".to_string()))?;
    crate::routes::oauth_google::confirm_password(&hash, password)
}

/// POST /api/admin/mods/staged/{mods|plugins|client} -- stage one jar for
/// the next season, or (`client`) add a client-only mod for players now.
/// Multipart: `password` (the account's own), then `file`.
async fn upload(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::ModsUpload>,
    path: web::Path<String>,
    mut payload: actix_multipart::Multipart,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    if path.as_str() == "client" {
        return upload_client_only(&state, &actor, &mut payload).await;
    }
    let kind = kind_of(&path)?;
    if let Some(why) = frozen(&state) {
        return Err(AppError::Conflict(why));
    }
    let (password, file, incoming) = receive_upload(&state, &mut payload).await?;
    let shown = format!("{}/{file}", kind.as_str());
    let record = audit_or_refuse(&state, &actor, Kind::Mods, &format!("upload {shown}"), Some(&shown)).await?;

    let result: Result<next_mods::Upload, AppError> = async {
        confirm_password(&state, &actor, password.as_deref()).await?;
        let _staging = LOCK.lock().await;
        if let Some(why) = frozen(&state) {
            return Err(AppError::Conflict(why));
        }
        let by = actor.username.clone();
        let cfg = state.config.clone();
        let file = file.clone();
        Ok(blocking(move || Staging::new(&cfg).add(incoming, kind, &file, &by)).await??)
    }
    .await;
    let (outcome, detail) = match &result {
        Ok(up) => (Outcome::Ok, format!("{} bytes, sha256 {}", up.size, up.sha256)),
        Err(e) => (Outcome::Failed, e.to_string()),
    };
    audit::finish(&state.pool, &state.console.audit, record, outcome, Some(&detail)).await;
    let staged = result?;
    log::info!("mods: {} staged {shown} (sha256 {})", actor.username, staged.sha256);
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "uploaded": staged,
        "overview": overview_json(&state, true).await?,
    })))
}

/// A client-only mod: on the download page as soon as it is added.
async fn upload_client_only(
    state: &web::Data<AppState>,
    actor: &Principal,
    payload: &mut actix_multipart::Multipart,
) -> Result<HttpResponse, AppError> {
    let (password, file, incoming) = receive_upload(state, payload).await?;
    let shown = format!("client/{file}");
    let record = audit_or_refuse(state, actor, Kind::Mods, &format!("add client-only mod {file}"), Some(&shown)).await?;
    let result: Result<client_only::Added, AppError> = async {
        confirm_password(state, actor, password.as_deref()).await?;
        let _client = client_only::LOCK.lock().await;
        let cfg = state.config.clone();
        let file = file.clone();
        Ok(blocking(move || ClientOnly::new(&cfg).add(&cfg, incoming, &file)).await??)
    }
    .await;
    let (outcome, detail) = match &result {
        Ok(added) => (Outcome::Ok, format!("{} bytes, sha256 {}", added.jar.size, added.sha256)),
        Err(e) => (Outcome::Failed, e.to_string()),
    };
    audit::finish(&state.pool, &state.console.audit, record, outcome, Some(&detail)).await;
    let added = result?;
    log::info!("mods: {} added client-only mod {file} (sha256 {})", actor.username, added.sha256);
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "uploaded": added,
        "overview": overview_json(state, true).await?,
    })))
}

/// DELETE /api/admin/mods/client/{file} -- take a client-only mod off the
/// download page.
async fn remove_client_only(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::ModsUpload>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let file = path.into_inner();
    check_jar_name(&file)?;
    let shown = format!("client/{file}");
    let record = audit_or_refuse(&state, &actor, Kind::Mods, &format!("remove client-only mod {file}"), Some(&shown)).await?;
    let result: Result<(), AppError> = async {
        let _client = client_only::LOCK.lock().await;
        let cfg = state.config.clone();
        Ok(blocking(move || ClientOnly::new(&cfg).remove(&file)).await??)
    }
    .await;
    let detail = result.as_ref().err().map(|e| e.to_string());
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;
    result?;
    Ok(HttpResponse::Ok().json(overview_json(&state, true).await?))
}

/// Run one change to the staging area under the lock, recorded in the audit
/// log, and answer with the new overview.
async fn staged_change<F>(state: &AppState, actor: &Principal, command: String, target: String, change: F) -> Result<HttpResponse, AppError>
where
    F: FnOnce(&Staging, &crate::config::AppConfig) -> Result<(), next_mods::StageError> + Send + 'static,
{
    let record = audit_or_refuse(state, actor, Kind::Mods, &command, Some(&target)).await?;
    let result: Result<(), AppError> = async {
        let _staging = LOCK.lock().await;
        if let Some(why) = frozen(state) {
            return Err(AppError::Conflict(why));
        }
        let cfg = state.config.clone();
        Ok(blocking(move || change(&Staging::new(&cfg), &cfg)).await??)
    }
    .await;
    let detail = result.as_ref().err().map(|e| e.to_string());
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;
    result?;
    Ok(HttpResponse::Ok().json(overview_json(state, true).await?))
}

/// DELETE /api/admin/mods/staged/{kind}/{file} -- take a staged jar back out.
async fn unstage(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::ModsUpload>,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let (kind, file) = path.into_inner();
    let kind = kind_of(&kind)?;
    check_jar_name(&file)?;
    let shown = format!("{}/{file}", kind.as_str());
    staged_change(&state, &actor, format!("unstage {shown}"), shown, move |s, _| s.unstage(kind, &file).map(|_| ())).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemovalBody {
    kind: String,
    file: String,
    /// `true`: the next season goes without it. `false`: it stays.
    remove: bool,
}

/// PUT /api/admin/mods/removals -- mark a current jar to go, or to stay.
async fn set_removal(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::ModsUpload>,
    body: web::Json<RemovalBody>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let RemovalBody { kind, file, remove } = body.into_inner();
    let kind = kind_of(&kind)?;
    check_jar_name(&file)?;
    let shown = format!("{}/{file}", kind.as_str());
    let verb = if remove { "drop" } else { "keep" };
    let by = actor.username.clone();
    staged_change(&state, &actor, format!("{verb} {shown}"), shown, move |s, cfg| {
        s.set_removal(cfg, kind, &file, remove, &by)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SideBody {
    /// The mod's key, as the overview gives it.
    key: String,
    /// `required`, `optional` or `server`; `null` to go back to what the jar
    /// says.
    side: Option<String>,
}

/// PUT /api/admin/mods/sides -- say whether players need a mod. Changes the
/// public download page straight away; it isn't staged.
async fn set_side(
    req: HttpRequest,
    state: web::Data<AppState>,
    actor: Require<perm::ModsUpload>,
    body: web::Json<SideBody>,
) -> Result<HttpResponse, AppError> {
    panel_only(&req)?;
    let SideBody { key, side } = body.into_inner();
    let side = match side.as_deref() {
        None => None,
        Some(s) => Some(Side::parse(s).ok_or_else(|| AppError::BadRequest("Expected required, optional or server".to_string()))?),
    };
    if !client_mods::valid_key(&key) {
        return Err(AppError::BadRequest("That isn't a mod id".to_string()));
    }
    let cfg = state.config.clone();
    let wanted = key.clone();
    let known = blocking(move || {
        let current = client_mods::current(&cfg).map(|mods| mods.iter().any(|m| m.key == wanted));
        let staged = Staging::new(&cfg)
            .summary(&cfg)
            .map(|s| s.uploads.iter().any(|u| u.upload.ids.first() == Some(&wanted)))
            .unwrap_or(false);
        current.map(|c| c || staged)
    })
    .await?
    .map_err(unavailable)?;
    if !known {
        return Err(AppError::NotFound("No mod on the server or staged has that id".to_string()));
    }
    let label = side.map_or("auto", Side::as_str);
    let record = audit_or_refuse(&state, &actor, Kind::Mods, &format!("mark {key} as {label}"), Some(&key)).await?;
    let path = state.config.mod_sides_path.clone();
    let result = blocking(move || client_mods::set_override(&path, &key, side)).await?;
    let detail = result.as_ref().err().cloned();
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    audit::finish(&state.pool, &state.console.audit, record, outcome, detail.as_deref()).await;
    result.map_err(AppError::BadRequest)?;
    Ok(HttpResponse::Ok().json(overview_json(&state, true).await?))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.route("/season/mods", web::get().to(public_list))
        .route("/season/mods/bundle.zip", web::get().to(public_bundle))
        .route("/season/mods/files/{file}", web::get().to(public_file));
    cfg.service(
        web::scope("/admin/mods")
            .route("", web::get().to(overview))
            .route("/staged/{kind}", web::post().to(upload))
            .route("/staged/{kind}/{file}", web::delete().to(unstage))
            .route("/client/{file}", web::delete().to(remove_client_only))
            .route("/removals", web::put().to(set_removal))
            .route("/sides", web::put().to(set_side)),
    );
}
