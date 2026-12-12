//! A tenant host's sign-in, sign-out and member administration. Nobody signs
//! in here with a password: the portal does that once, for every tenant.
//!
//! - `GET /login` — remembers a random state in a cookie and sends the
//!   browser to the portal's `/tenants/{slug}/open`, which comes back with a
//!   single-use ticket.
//! - `GET /auth/handoff?token=…` — takes the ticket (it must be for this
//!   tenant, unexpired, unused, and match the state cookie), checks the
//!   membership and the profile's role, copies the account's email and name
//!   into the profile and starts this tenant's session.
//! - `GET|POST /logout` — ends this tenant's session, then the portal's.
//! - The account's own pages (`/register`, `/settings`, password reset, …)
//!   live in the portal: redirected there.
//! - `/users` — the members: the auth module's list, detail and role change
//!   on the tenant's database, plus invitations and removal (which keeps the
//!   member's data and never removes the last admin).

use actix_web::cookie::{Cookie, SameSite, time::Duration as CookieDuration};
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::json;

use super::portal::{has_other_admin_member, interstitial, see_other};
use super::{Site, TenantRef, platform};
use crate::AppData;
use crate::auth::{AuthUser, hash_token, new_single_use_token};
use crate::auth_module::{UserSearchParams, render_users, target_role, user_detail, user_update};
use crate::error::{AppError, AppResult};
use crate::rate_limiter::custom_rate_limiter;
use crate::structs::Role;

/// Invitations one tenant may send (or renew) per day — the brake on using
/// the invitation mail as a spam relay.
const INVITES_PER_DAY: i64 = 30;
/// `POST /users/invite` per client address: 10 at once, then one every 6 s.
const INVITE_PER_IP: (u64, u32) = (6, 10);
/// How long the handoff state cookie lives.
const STATE_COOKIE_MINUTES: i64 = 10;

/// Messages `/users` may be sent back with (anything else is ignored).
const USERS_FLASH: &[&str] = &[
    "invited",
    "invalid_email",
    "invalid_role",
    "invite_limit",
    "already_member",
    "invite_revoked",
];

pub(crate) fn mount<R: Role>(cfg: &mut web::ServiceConfig) {
    cfg.route("/login", web::get().to(login));
    cfg.route("/auth/handoff", web::get().to(handoff::<R>));
    cfg.route("/logout", web::get().to(logout::<R>));
    cfg.route("/logout", web::post().to(logout::<R>));
    for path in [
        "/register",
        "/register-success",
        "/forgot-password",
        "/reset-password",
        "/verify-email",
        "/verify-email-change",
        "/settings",
    ] {
        cfg.route(path, web::get().to(to_portal));
    }

    cfg.route("/users", web::get().to(users::<R>));
    cfg.service(
        web::resource("/users/invite")
            .route(web::post().to(invite::<R>))
            .wrap(custom_rate_limiter(INVITE_PER_IP.0, INVITE_PER_IP.1)),
    );
    cfg.route(
        "/users/invites/{id}/delete",
        web::post().to(revoke_invite::<R>),
    );
    cfg.route("/users/{id}", web::get().to(user_detail::<R>));
    cfg.route("/users/{id}", web::post().to(user_update::<R>));
    cfg.route("/users/{id}", web::delete().to(remove_member::<R>));
}

fn tenant_of(req: &HttpRequest) -> AppResult<std::sync::Arc<TenantRef>> {
    match super::site(req) {
        Some(Site::Tenant(tenant)) => Ok(tenant),
        _ => Err(AppError::NotFound("not a tenant".into())),
    }
}

/// The handoff state cookie's name — `__Host-` outside development, like
/// the session cookie, so a sibling subdomain can't plant one.
fn state_cookie_name(data: &AppData) -> &'static str {
    if data.env == crate::Env::Dev {
        "fse_handoff"
    } else {
        "__Host-fse_handoff"
    }
}

/// `Lax`, unlike the session cookie: it must come along on the top-level
/// navigation back from the portal.
fn state_cookie(data: &AppData, value: String, minutes: i64) -> Cookie<'static> {
    Cookie::build(state_cookie_name(data), value)
        .path("/")
        .same_site(SameSite::Lax)
        .secure(data.env != crate::Env::Dev)
        .http_only(true)
        .max_age(CookieDuration::minutes(minutes))
        .finish()
}

// ------------------------------------------------------------------ login

async fn login(req: HttpRequest, data: web::Data<AppData>) -> AppResult {
    let tenant = tenant_of(&req)?;
    let (state, _) = new_single_use_token();
    Ok(HttpResponse::SeeOther()
        .append_header((
            actix_web::http::header::LOCATION,
            format!(
                "{}/tenants/{}/open?state={state}",
                tenant.portal_url, tenant.slug
            ),
        ))
        .cookie(state_cookie(&data, state, STATE_COOKIE_MINUTES))
        .finish())
}

#[derive(Deserialize)]
struct HandoffQuery {
    token: Option<String>,
}

/// Turns a portal ticket into this tenant's session. Every failure goes to
/// the portal's chooser — never back to `/login`, which would loop.
async fn handoff<R: Role>(
    req: HttpRequest,
    data: web::Data<AppData>,
    query: web::Query<HandoffQuery>,
) -> AppResult {
    let tenant = tenant_of(&req)?;
    let clear_state = state_cookie(&data, String::new(), 0);
    let denied = || {
        let mut res = see_other(&format!("{}/?error=access_denied", tenant.portal_url));
        let _ = res.add_cookie(&clear_state);
        res
    };

    let browser_state = req
        .cookie(state_cookie_name(&data))
        .map(|c| c.value().to_string());
    // Every refusal goes into the tenant's audit log (when it has one).
    let refused = async |email: Option<&str>, reason: &str| -> AppResult {
        crate::audit::events::tenant_refused(&tenant.db, email, reason).await?;
        Ok(denied())
    };
    let (Some(token), Some(browser_state)) = (query.token.as_deref(), browser_state) else {
        return refused(None, "no_ticket").await;
    };
    let Some((account_id, state_hash)) =
        platform::consume_handoff(&tenant.platform, &hash_token(token), tenant.id).await?
    else {
        return refused(None, "bad_ticket").await;
    };
    let account = platform::account(&tenant.platform, account_id).await?;
    let email = account.as_ref().map(|a| a.email.clone());
    if state_hash != hash_token(&browser_state) {
        return refused(email.as_deref(), "state_mismatch").await;
    }
    let Some(profile) = platform::member_profile(&tenant.platform, tenant.id, account_id).await?
    else {
        return refused(email.as_deref(), "not_member").await;
    };
    let Some(account) = account else {
        return refused(None, "no_account").await;
    };
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id = ?")
        .bind(profile)
        .fetch_optional(&tenant.db)
        .await?;
    let Some(role) = role
        .and_then(|r| R::try_from_role_str(&r))
        .filter(|r| !r.is_none())
    else {
        return refused(Some(&account.email), "no_access").await;
    };

    // The account is the source of truth for who the member is: its current
    // email and name are copied in at every sign-in.
    if let Err(err) =
        sqlx::query("UPDATE users SET email = ?, first_name = ?, last_name = ? WHERE id = ?")
            .bind(&account.email)
            .bind(&account.first_name)
            .bind(&account.last_name)
            .bind(profile)
            .execute(&tenant.db)
            .await
    {
        tracing::warn!(tenant.id = tenant.id, profile, error = %err, "syncing a member's profile failed");
    }

    crate::audit::events::by_user(&req, profile, "sign_in", json!({ "role": role.as_str() }))
        .await?;
    let jwt = crate::auth::create_tenant_session_jwt(
        profile,
        &role,
        tenant.id,
        account_id,
        data.jwt_secret(),
    )
    .map_err(|e| AppError::Internal(format!("JWT creation error: {e}")))?;
    let mut res = interstitial(&format!("{}/", data.lang_prefix(&req)));
    res.add_cookie(&crate::auth::token_cookie_for(&req, &data, jwt))
        .map_err(|e| AppError::Internal(e.to_string()))?;
    res.add_cookie(&clear_state)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(res)
}

/// Ends this tenant's session (server-side, for every device), then sends
/// the browser to the portal's logout, which ends the account's session —
/// and with it every tenant's.
async fn logout<R: Role>(req: HttpRequest, data: web::Data<AppData>) -> AppResult {
    let tenant = tenant_of(&req)?;
    if let Ok(claims) = crate::auth::read_jwt::<R>(&req)
        && crate::auth::session_is_current(
            &tenant.db,
            crate::auth::site_key(&req),
            claims.sub,
            claims.iat,
        )
        .await?
    {
        crate::auth::revoke_sessions(&tenant.db, claims.sub).await?;
        crate::audit::events::by_user(&req, claims.sub, "sign_out", json!({})).await?;
    }
    let mut res = interstitial(&format!("{}/logout", tenant.portal_url));
    res.add_cookie(&crate::auth::logout_cookie_for(&req, &data))
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(res)
}

async fn to_portal(req: HttpRequest) -> AppResult {
    let tenant = tenant_of(&req)?;
    Ok(see_other(&format!("{}{}", tenant.portal_url, req.path())))
}

// ---------------------------------------------------------------- members

#[derive(Deserialize)]
struct UsersFlash {
    flash: Option<String>,
}

async fn users<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    query: web::Query<UserSearchParams>,
    flash: web::Query<UsersFlash>,
) -> AppResult {
    let tenant = tenant_of(&req)?;
    let can_invite = user.claims.role.has_permission("users.write");
    let invites: Vec<serde_json::Value> = if can_invite {
        platform::pending_invites(&tenant.platform, tenant.id)
            .await?
            .into_iter()
            .map(|i| {
                json!({
                    "id": i.id,
                    "email": i.email,
                    "role": i.role,
                    "expires_at": i.expires_at.format("%Y-%m-%d").to_string(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    // The roles this member may hand out (never the no-access one).
    let invite_roles: Vec<serde_json::Value> = R::all()
        .iter()
        .filter(|r| !r.is_none() && r.is_covered_by(&user.claims.role))
        .map(|r| json!({ "value": r.as_str(), "label": r.as_str() }))
        .collect();
    // Shown as finished sentences: the page is shared with apps that have
    // no `t.tenancy` texts to look keys up in.
    let (invite_success, invite_error) = match flash.flash.as_deref() {
        Some(key @ ("invited" | "invite_revoked")) => {
            (Some(super::text(&req, "messages", key)), None)
        }
        Some(key) if USERS_FLASH.contains(&key) => (None, Some(super::text(&req, "errors", key))),
        _ => (None, None),
    };
    render_users(
        &req,
        &user,
        &query,
        json!({
            "can_invite": can_invite,
            "invites": invites,
            "invite_roles": invite_roles,
            "invite_success": invite_success,
            "invite_error": invite_error,
        }),
    )
    .await
}

#[derive(Deserialize)]
struct InviteForm {
    email: String,
    role: String,
}

/// Invites an address with a role. The invitation is a row in the platform
/// database and a mail with a link to the portal — nothing is created for
/// the address: it is accepted by whoever proves they own it (a verified
/// account with exactly that email). The answer is the same for any
/// address, so it says nothing about who has an account.
async fn invite<R: Role>(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: AuthUser<R>,
    form: web::Form<InviteForm>,
) -> AppResult {
    let tenant = tenant_of(&req)?;
    user.require_permission("users.write")?;
    let back = |flash: &str| see_other(&format!("{}/users?flash={flash}", data.lang_prefix(&req)));

    let email = crate::text::normalize_email(&form.email);
    if !validator::ValidateEmail::validate_email(&email) {
        return Ok(back("invalid_email"));
    }
    let Some(role) = R::try_from_role_str(&form.role).filter(|r| !r.is_none()) else {
        return Ok(back("invalid_role"));
    };
    if !role.is_covered_by(&user.claims.role) {
        return Err(AppError::NoAuth);
    }
    let day_ago = platform::now() - chrono::Duration::days(1);
    if platform::count_invites_since(&tenant.platform, tenant.id, day_ago).await? >= INVITES_PER_DAY
    {
        return Ok(back("invite_limit"));
    }
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(&email)
        .fetch_optional(&tenant.db)
        .await?;
    if let Some(id) = existing
        && platform::profile_account(&tenant.platform, tenant.id, id)
            .await?
            .is_some()
    {
        return Ok(back("already_member"));
    }

    platform::upsert_invite(
        &tenant.platform,
        tenant.id,
        &email,
        role.as_str(),
        Some(user.claims.sub),
    )
    .await?;
    crate::audit::events::done_by(
        &req,
        user.claims.sub,
        "member_invited",
        json!({ "email": email, "role": role.as_str() }),
    )
    .await?;
    let t = data.locale(&data.request_lang(&req));
    let subject = t["tenancy"]["invite_email"]["subject"]
        .as_str()
        .unwrap_or("Invitation")
        .to_string();
    crate::auth_module::send_template_mail(
        &data,
        &req,
        &email,
        "emails/tenant-invite",
        &subject,
        &json!({
            "tenant_name": tenant.name,
            "portal_url": tenant.portal_url,
            "base_url": tenant.portal_url,
        }),
    )
    .await?;
    tracing::info!(tenant.id = tenant.id, "invitation sent");
    Ok(back("invited"))
}

async fn revoke_invite<R: Role>(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: AuthUser<R>,
    path: web::Path<i64>,
) -> AppResult {
    let tenant = tenant_of(&req)?;
    user.require_permission("users.write")?;
    platform::delete_invite(&tenant.platform, *path, tenant.id).await?;
    crate::audit::events::done_by(
        &req,
        user.claims.sub,
        "invite_revoked",
        json!({ "invite": *path }),
    )
    .await?;
    Ok(see_other(&format!(
        "{}/users?flash=invite_revoked",
        data.lang_prefix(&req)
    )))
}

/// Removes a member: the profile stays (the app's rows keep pointing at
/// it) but gets the no-access role, an address nobody owns and a revoked
/// session, and the membership is dropped. The last admin can't be removed —
/// the tenant would have nobody to administer it.
async fn remove_member<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    path: web::Path<i64>,
) -> AppResult<HttpResponse> {
    let tenant = tenant_of(&req)?;
    user.require_permission("users.write")?;
    let id = *path;
    let target = target_role::<R>(&tenant.db, id).await?;
    if !target.is_covered_by(&user.claims.role) {
        return Err(AppError::NoAuth);
    }
    let admin_roles = super::admin_roles::<R>();
    if target.is_admin() && !has_other_admin_member(&tenant, id, &admin_roles).await? {
        return Err(AppError::BadRequest(
            "the last admin of a tenant can't be removed".into(),
        ));
    }
    let no_access = R::all()
        .iter()
        .find(|r| r.is_none())
        .map_or("none", Role::as_str);
    let email: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(&tenant.db)
        .await?;
    sqlx::query("UPDATE users SET role = ?, email = ?, sessions_valid_after = ? WHERE id = ?")
        .bind(no_access)
        .bind(format!("removed-{id}@{}.invalid", tenant.slug))
        .bind(chrono::Utc::now().timestamp())
        .bind(id)
        .execute(&tenant.db)
        .await?;
    crate::auth::invalidate_session_cache(id);
    platform::remove_member_profile(&tenant.platform, tenant.id, id).await?;
    crate::audit::events::about_user(
        &req,
        user.claims.sub,
        id,
        "member_removed",
        json!({ "email": email, "role": target.as_str() }),
    )
    .await?;
    tracing::info!(tenant.id = tenant.id, profile = id, "member removed");
    Ok(HttpResponse::Ok().finish())
}
