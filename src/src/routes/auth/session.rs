use actix_web::cookie::time::Duration as CookieDuration;
use actix_web::cookie::{Cookie, SameSite};
use actix_web::{web, HttpRequest, HttpResponse};
use bcrypt::{hash, verify, DEFAULT_COST};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::access::{permission_names, store, Permission};
use crate::error::AppError;
use crate::middleware::auth::{authenticate, create_jwt};
use crate::middleware::auth_failopen::OptionalAuthUser;
use crate::AppState;
use crate::middleware::rate_limit::RateLimiter;

use super::common::*;
use super::email::send_confirmation;
use crate::email;

const SEVEN_DAYS_SECS: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Deserialize)]
pub struct RegisterBody {
    pub username: Option<String>,
    pub password: Option<String>,
    pub hwid: Option<String>,
    /// Optional. Never stored as the account's address directly: a
    /// confirmation link is sent and the address counts once it is opened,
    /// exactly as when it is added later from the settings page.
    pub email: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginBody {
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VCredsBody {
    pub username: Option<String>,
    pub password: Option<String>,
}

pub(super) fn build_user_token_cookie(token: &str) -> Cookie<'static> {
    Cookie::build("userToken", token.to_string())
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Lax)
        .max_age(CookieDuration::days(7))
        .path("/")
        .finish()
}

pub(super) fn clear_cookie(name: &str) -> Cookie<'static> {
    Cookie::build(name.to_string(), "")
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Lax)
        .max_age(CookieDuration::seconds(0))
        .path("/")
        .finish()
}

/// POST /register
pub(super) async fn register(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
    body: web::Json<RegisterBody>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let username = body
        .username
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;
    if !valid_username(username) {
        return Err(AppError::BadRequest(USERNAME_RULE.to_string()));
    }
    let password = body
        .password
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;

    // Checked before anything is created, so a typo does not leave behind an
    // account the person thinks has no address. Blank means none given.
    let address = match body.email.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        Some(raw) => Some(email::normalize_address(raw).ok_or_else(|| {
            AppError::BadRequest("That does not look like an email address.".to_string())
        })?),
        None => None,
    };

    // Check HWID
    let hwid = match &body.hwid {
        Some(h) if !h.is_empty() => h.clone(),
        _ => {
            return Ok(HttpResponse::Unauthorized()
                .json(json!({ "error": "Could not validate your device" })));
        }
    };

    // Check poison hwids
    let poisoned: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM poison_hwids WHERE hwid = ?")
            .bind(&hwid)
            .fetch_optional(&state.pool)
            .await?;
    if poisoned.is_some() {
        return Ok(
            HttpResponse::Forbidden().json(json!({ "error": "This device is banned." }))
        );
    }

    // Check username uniqueness
    let existing: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&state.pool)
            .await?;
    if existing.is_some() {
        return Ok(
            HttpResponse::Conflict().json(json!({ "error": "Username already taken" }))
        );
    }

    let hashed = hash(password, DEFAULT_COST)?;
    let user_id = Uuid::new_v4().to_string();

    sqlx::query("INSERT INTO users (id, username, password_hash) VALUES (?, ?, ?)")
        .bind(&user_id)
        .bind(username)
        .bind(&hashed)
        .execute(&state.pool)
        .await?;

    // A new account starts at session version 0 (the column default).
    let token = create_jwt(username, &user_id, false, 0, &state.config.jwt_secret, SEVEN_DAYS_SECS)
        .map_err(|e| AppError::Internal(format!("JWT error: {}", e)))?;

    let cookie = build_user_token_cookie(&token);

    // The account exists by now, so a problem with the email does not undo
    // the registration; the reply says what happened and the address can be
    // added again from the settings page.
    let email_status = match &address {
        None => None,
        Some(_) if !state.config.email_enabled() => Some("unavailable"),
        Some(_) if !email::take_send_budget() => Some("not_sent"),
        Some(address) => {
            if send_confirmation(&state, &user_id, username, address).await? {
                Some("sent")
            } else {
                Some("not_sent")
            }
        }
    };

    let mut reply = json!({ "message": "Registration successful", "token": token });
    if let (Some(address), Some(status)) = (&address, email_status) {
        reply["emailStatus"] = json!(status);
        reply["emailMessage"] = json!(match status {
            "sent" => format!("We sent a link to {address}. Open it to confirm the address."),
            "unavailable" => "Email is not set up on this server yet, so the address was not saved. You can add it later in your account settings.".to_string(),
            _ => "The confirmation email could not be sent. You can add the address again in your account settings.".to_string(),
        });
        if status == "sent" {
            reply["pendingEmail"] = json!(address);
        }
    }

    Ok(HttpResponse::Ok().cookie(cookie).json(reply))
}

/// POST /login
pub(super) async fn login(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
    body: web::Json<LoginBody>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let username = body
        .username
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;
    let password = body
        .password
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;

    #[derive(sqlx::FromRow)]
    struct UserRow {
        id: String,
        password_hash: String,
        is_og: bool,
        session_version: u32,
    }

    let user: Option<UserRow> =
        sqlx::query_as("SELECT id, password_hash, is_og, session_version FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&state.pool)
            .await?;

    let user = user.ok_or_else(|| AppError::Unauthorized("Invalid credentials".to_string()))?;

    let valid = verify(password, &user.password_hash)?;
    if !valid {
        return Err(AppError::Unauthorized("Invalid credentials".to_string()));
    }

    let token = create_jwt(
        username,
        &user.id,
        user.is_og,
        user.session_version,
        &state.config.jwt_secret,
        SEVEN_DAYS_SECS,
    )
    .map_err(|e| AppError::Internal(format!("JWT error: {}", e)))?;

    let cookie = build_user_token_cookie(&token);
    let (roles, perms) = store::grants_for(&state.pool, &user.id).await?;

    Ok(HttpResponse::Ok().cookie(cookie).json(json!({
        "message": "Login successful",
        "token": token,
        // Holds the admin role. Kept for callers written before roles.
        "isAdmin": perms.is_superuser(),
        // Whether the admin panel will let this account in; the login pages
        // use it to decide where to send someone.
        "canAccessPanel": perms.has(Permission::PanelAccess),
        "roles": roles,
        "permissions": permission_names(&perms)
    })))
}

/// POST /v-creds
pub(super) async fn validate_credentials(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
    body: web::Json<VCredsBody>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let username = body
        .username
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;
    let password = body
        .password
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Missing username or password".to_string()))?;

    #[derive(sqlx::FromRow)]
    struct UserRow {
        id: String,
        password_hash: String,
        is_member: bool,
    }

    let user: Option<UserRow> = sqlx::query_as(
        "SELECT id, password_hash, is_member FROM users WHERE username = ?",
    )
    .bind(username)
    .fetch_optional(&state.pool)
    .await?;

    let user = user.ok_or_else(|| AppError::Unauthorized("Invalid credentials".to_string()))?;

    let valid = verify(password, &user.password_hash)?;
    if !valid {
        return Err(AppError::Unauthorized("Invalid credentials".to_string()));
    }

    let (_, perms) = store::grants_for(&state.pool, &user.id).await?;

    Ok(HttpResponse::Ok().json(json!({
        "message": "Credentials valid",
        "isAdmin": perms.is_superuser(),
        "isMember": user.is_member,
        "permissions": permission_names(&perms)
    })))
}

/// GET /validate
pub(super) async fn validate(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let token = req
        .cookie("userToken")
        .map(|c| c.value().to_string())
        .ok_or_else(|| AppError::Unauthorized("Not logged in".to_string()))?;

    let claims = authenticate(&state, &token).await?;

    #[derive(sqlx::FromRow)]
    struct UserRow {
        username: String,
        is_chatallowed: bool,
    }

    let user: Option<UserRow> =
        sqlx::query_as("SELECT username, is_chatallowed FROM users WHERE id = ?")
            .bind(&claims.id)
            .fetch_optional(&state.pool)
            .await?;

    let user = user.ok_or_else(|| AppError::Unauthorized("Invalid user".to_string()))?;
    let (roles, perms) = store::grants_for(&state.pool, &claims.id).await?;

    Ok(HttpResponse::Ok().json(json!({
        "username": user.username,
        // The AI group chat server treats this as "may administer the chat".
        // It means "holds the admin role", exactly as `is_admin = 1` did.
        "isAdmin": perms.is_superuser(),
        "roles": roles,
        "permissions": permission_names(&perms),
        // Read by the AI group chat server, which only admits accounts with this set.
        "isChatAllowed": user.is_chatallowed
    })))
}

/// POST /refresh-token
pub(super) async fn refresh_token(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let token = req
        .cookie("refreshToken")
        .map(|c| c.value().to_string())
        .ok_or_else(|| AppError::Unauthorized("No refresh token".to_string()))?;

    let decoded = authenticate(&state, &token)
        .await
        .map_err(|_| AppError::Forbidden("Invalid refresh token".to_string()))?;

    let new_access_token = create_jwt(
        &decoded.username,
        &decoded.id,
        decoded.is_og,
        decoded.session_version,
        &state.config.jwt_secret,
        15 * 60, // 15 minutes
    )
    .map_err(|e| AppError::Internal(format!("JWT error: {}", e)))?;

    let cookie = Cookie::build("authToken", new_access_token.clone())
        .http_only(false)
        .secure(true)
        .same_site(SameSite::None)
        .max_age(CookieDuration::seconds(900))
        .path("/")
        .finish();

    Ok(HttpResponse::Ok()
        .cookie(cookie)
        .json(json!({ "accessToken": new_access_token })))
}

/// POST /logout
pub(super) async fn logout(
    req: HttpRequest,
    limiter: web::Data<RateLimiter>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    Ok(HttpResponse::Ok()
        .cookie(clear_cookie("userToken"))
        .json(json!({ "message": "Logged out successfully" })))
}

/// POST /purge-logout
pub(super) async fn purge_logout(
    req: HttpRequest,
    limiter: web::Data<RateLimiter>,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    Ok(HttpResponse::Ok()
        .cookie(clear_cookie("userToken"))
        .cookie(clear_cookie("authToken"))
        .cookie(clear_cookie("refreshToken"))
        .json(json!({ "message": "Logged out successfully" })))
}

/// GET /logged-in
pub(super) async fn logged_in(
    req: HttpRequest,
    state: web::Data<AppState>,
    limiter: web::Data<RateLimiter>,
    opt_auth: OptionalAuthUser,
) -> Result<HttpResponse, AppError> {
    check_rate_limit(&req, &limiter)?;

    let user = match opt_auth.0 {
        Some(u) => u,
        None => return Ok(HttpResponse::Ok().json(json!({ "loggedIn": false }))),
    };

    if user.username.is_empty() {
        return Ok(HttpResponse::Ok().json(json!({ "loggedIn": false })));
    }

    let exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE username = ?")
            .bind(&user.username)
            .fetch_optional(&state.pool)
            .await?;

    match exists {
        Some(_) => Ok(HttpResponse::Ok().json(json!({ "loggedIn": true }))),
        None => Ok(HttpResponse::Ok().json(json!({ "loggedIn": false }))),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The regression this guards: with `SameSite=Strict` the browser sends no
    /// cookie at all on a navigation that started somewhere else, so following
    /// a link into the panel bounced a valid session to the login page.
    #[test]
    fn the_session_cookie_survives_a_link_from_another_site() {
        let cookie = build_user_token_cookie("token");
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
    }

    /// Lax is as far as this goes. `None` would attach the session to every
    /// cross-site request there is, including the forged POSTs Lax exists to
    /// stop.
    #[test]
    fn the_session_cookie_is_not_sent_cross_site_wholesale() {
        let cookie = build_user_token_cookie("token");
        assert_ne!(cookie.same_site(), Some(SameSite::None));
        assert!(cookie.http_only().unwrap_or(false));
        assert!(cookie.secure().unwrap_or(false));
    }

    /// A cookie is only replaced by one carrying the same attributes, so the
    /// clearing cookie has to track whatever the issued one does.
    #[test]
    fn logging_out_clears_the_cookie_it_actually_set() {
        let issued = build_user_token_cookie("token");
        let cleared = clear_cookie("userToken");

        assert_eq!(cleared.same_site(), issued.same_site());
        assert_eq!(cleared.path(), issued.path());
        assert_eq!(cleared.http_only(), issued.http_only());
        assert_eq!(cleared.secure(), issued.secure());
    }
}
