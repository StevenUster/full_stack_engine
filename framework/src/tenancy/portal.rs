//! The portal's own pages (next to the auth module's flows, which run there
//! unchanged on the platform database):
//!
//! - `GET /` — the account's tenants (each links to that tenant's `/login`),
//!   its pending invitations, and a way to create a tenant.
//! - `GET|POST /tenants/new` — self-service signup of a tenant.
//! - `GET /tenants/{slug}/open?state=…` — where a tenant's `/login` sends the
//!   browser: issues the single-use handoff ticket and sends it back.
//! - `POST /invites/{id}/accept|decline`.

use actix_web::http::header::{CACHE_CONTROL, LOCATION};
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::json;

use super::{Site, TenancyState, platform, registry};
use crate::RenderTplExt as _;
use crate::auth::{AuthUser, hash_token, new_single_use_token};
use crate::error::{AppError, AppResult};
use crate::rate_limiter::custom_rate_limiter;
use crate::structs::DefaultRole;

/// Subdomains no tenant may take: infrastructure names a mail client, a
/// browser or an operator expects to mean something else.
const RESERVED: &[&str] = &[
    "www",
    "api",
    "app",
    "apps",
    "admin",
    "administrator",
    "root",
    "portal",
    "login",
    "auth",
    "account",
    "accounts",
    "mail",
    "email",
    "smtp",
    "imap",
    "pop",
    "pop3",
    "webmail",
    "mx",
    "static",
    "assets",
    "cdn",
    "media",
    "uploads",
    "files",
    "status",
    "docs",
    "doc",
    "help",
    "support",
    "blog",
    "dev",
    "test",
    "testing",
    "stage",
    "staging",
    "prod",
    "demo",
    "localhost",
    "autodiscover",
    "autoconfig",
    "mta-sts",
    "wpad",
    "ftp",
    "sftp",
    "ns",
    "ns1",
    "ns2",
    "dns",
    "vpn",
    "git",
    "billing",
    "pay",
    "payment",
    "shop",
    "status-page",
    "security",
    "abuse",
    "postmaster",
    "hostmaster",
    "webmaster",
    "noreply",
    "no-reply",
];

/// Errors the chooser may be sent back with (anything else is ignored).
const CHOOSER_ERRORS: &[&str] = &["access_denied"];

/// Tenant creations per client address: 5 at once, then one a minute.
const CREATE_PER_IP: (u64, u32) = (60, 5);

/// A DNS label a tenant could have: `[a-z0-9-]`, 1–63, no edge `-`.
pub(crate) fn is_valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Why `slug` can't be a new tenant's subdomain, or `None`.
pub(crate) fn slug_error(slug: &str) -> Option<&'static str> {
    if !(3..=40).contains(&slug.len()) || !is_valid_label(slug) {
        return Some("slug_invalid");
    }
    // `xn--` is punycode: a lookalike of another tenant's name.
    if slug.starts_with("xn--") || RESERVED.contains(&slug) {
        return Some("slug_reserved");
    }
    None
}

pub(crate) fn mount(cfg: &mut web::ServiceConfig) {
    cfg.route("/", web::get().to(chooser));
    cfg.route("/tenants/new", web::get().to(new_form));
    cfg.service(
        web::resource("/tenants/new")
            .route(web::post().to(create))
            .wrap(custom_rate_limiter(CREATE_PER_IP.0, CREATE_PER_IP.1)),
    );
    cfg.route("/tenants/{slug}/open", web::get().to(open));
    cfg.route("/invites/{id}/accept", web::post().to(accept_invite));
    cfg.route("/invites/{id}/decline", web::post().to(decline_invite));
}

/// A page that sends the browser on to `url` (`<meta http-equiv=refresh>`).
///
/// Used instead of a redirect where one would cross from the portal to a
/// tenant or back right after a form was posted: the CSP's
/// `form-action 'self'` also covers the redirects a form submission
/// follows, so the browser would refuse it. A fresh navigation is not a form
/// submission. It is also where a just-set `SameSite=Strict` cookie is sent
/// reliably, even when the chain of redirects began on another site.
pub(crate) fn interstitial(url: &str) -> HttpResponse {
    // Escaped for an attribute value; `/` stays readable (unlike
    // `tera::escape_html`, which encodes it too).
    let url = url
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .insert_header((CACHE_CONTROL, "no-store"))
        .body(format!(
            "<!doctype html><html><head><meta charset=\"utf-8\">\
             <meta http-equiv=\"refresh\" content=\"0;url={url}\"><title>…</title></head>\
             <body><p><a href=\"{url}\">→</a></p></body></html>"
        ))
}

pub(crate) fn see_other(location: &str) -> HttpResponse {
    HttpResponse::SeeOther()
        .append_header((LOCATION, location.to_string()))
        .finish()
}

fn state_of(req: &HttpRequest) -> AppResult<web::Data<TenancyState>> {
    req.app_data::<web::Data<TenancyState>>()
        .cloned()
        .ok_or_else(|| AppError::Internal("tenancy state missing".into()))
}

async fn signed_in_account(
    state: &TenancyState,
    user: &AuthUser<DefaultRole>,
) -> AppResult<platform::Account> {
    platform::account(state.platform(), user.claims.sub)
        .await?
        .ok_or(AppError::NoAuth)
}

// ------------------------------------------------------------------ chooser

#[derive(Deserialize)]
struct ChooserQuery {
    error: Option<String>,
}

async fn chooser(
    req: HttpRequest,
    user: AuthUser<DefaultRole>,
    query: web::Query<ChooserQuery>,
) -> AppResult {
    let state = state_of(&req)?;
    let account = signed_in_account(&state, &user).await?;
    let tenants: Vec<serde_json::Value> = platform::memberships(state.platform(), account.id)
        .await?
        .into_iter()
        .map(|t| {
            json!({
                "name": t.name,
                "slug": t.slug,
                "url": format!("{}/login", state.registry.tenant_url(&t.slug)),
            })
        })
        .collect();
    // Only a proven address may see (and accept) what was sent to it.
    let invites: Vec<serde_json::Value> = if account.is_verified {
        platform::invites_for(state.platform(), &account.email)
            .await?
            .into_iter()
            .map(|i| json!({ "id": i.id, "tenant_name": i.tenant_name, "role": i.role }))
            .collect()
    } else {
        Vec::new()
    };
    let created = platform::count_created_by(state.platform(), account.id).await?;
    let error = query
        .error
        .as_deref()
        .filter(|e| CHOOSER_ERRORS.contains(e));
    Ok(req
        .render_tpl(
            "portal",
            &json!({
                "tenants": tenants,
                "invites": invites,
                "can_create": created < state.def.max_tenants_per_account,
                "error": error,
            }),
        )
        .await)
}

// --------------------------------------------------------------- new tenant

async fn new_form(req: HttpRequest, _user: AuthUser<DefaultRole>) -> AppResult {
    let state = state_of(&req)?;
    Ok(req
        .render_tpl(
            "portal/new-tenant",
            &json!({ "domain": state.registry.domain() }),
        )
        .await)
}

#[derive(Deserialize)]
struct NewTenantForm {
    name: String,
    slug: String,
}

async fn create(
    req: HttpRequest,
    user: AuthUser<DefaultRole>,
    form: web::Form<NewTenantForm>,
) -> AppResult {
    let state = state_of(&req)?;
    let name = form.name.trim().to_string();
    let slug = form.slug.trim().to_ascii_lowercase();
    let refuse = |error: &str| {
        let ctx = json!({
            "name": name,
            "slug": slug,
            "error": error,
            "domain": state.registry.domain(),
        });
        async move { Ok::<HttpResponse, AppError>(req.render_tpl("portal/new-tenant", &ctx).await) }
    };

    if name.is_empty() || name.chars().count() > 100 {
        return refuse("name_invalid").await;
    }
    if let Some(error) = slug_error(&slug) {
        return refuse(error).await;
    }
    let account = signed_in_account(&state, &user).await?;
    if !account.is_verified {
        return refuse("not_verified").await;
    }
    let db = state.platform();
    if platform::count_created_by(db, account.id).await? >= state.def.max_tenants_per_account {
        return refuse("tenant_limit").await;
    }
    let day_ago = platform::now() - chrono::Duration::days(1);
    if platform::count_created_since(db, day_ago).await? >= state.signups_per_day {
        tracing::warn!("tenant signups reached TENANT_SIGNUPS_PER_DAY; refusing until tomorrow");
        return refuse("signups_paused").await;
    }
    let Some(role) = (state.def.admin_roles)().into_iter().next() else {
        return Err(AppError::Internal(
            "tenancy needs an admin role in define_roles! for a tenant's founder".into(),
        ));
    };

    let Some(tenant) = state
        .registry
        .provision(&slug, &name, &account, role)
        .await?
    else {
        return refuse("slug_taken").await;
    };
    crate::audit::record(
        state.platform(),
        crate::audit::Entry::access("tenant_created")
            .by(account.id)
            .on("users", account.id)
            .data(json!({ "slug": tenant.slug, "name": tenant.name })),
    )
    .await?;
    if let Some(profile) = platform::member_profile(state.platform(), tenant.id, account.id).await?
    {
        crate::audit::record(
            tenant.db(),
            crate::audit::Entry::system("tenant_created")
                .by(profile)
                .data(json!({ "slug": tenant.slug, "name": tenant.name })),
        )
        .await?;
    }
    tracing::info!(tenant.id = tenant.id, tenant.slug = %tenant.slug, account.id = account.id, "tenant created");
    Ok(interstitial(&format!("{}/login", tenant.base_url)))
}

// ---------------------------------------------------------------- handoff

#[derive(Deserialize)]
struct OpenQuery {
    state: Option<String>,
}

/// Issues the ticket that carries this portal session into tenant `slug`.
/// `state` is the value the tenant's `/login` put in its own cookie: the
/// ticket is only honoured by the browser holding it, so a ticket fished
/// out of a link can't sign someone else in.
async fn open(
    req: HttpRequest,
    user: AuthUser<DefaultRole>,
    path: web::Path<String>,
    query: web::Query<OpenQuery>,
) -> AppResult {
    let state = state_of(&req)?;
    let denied = || see_other("/?error=access_denied");
    let Some(tenant) = state.registry.get(&path).await? else {
        return Ok(denied());
    };
    if platform::member_profile(state.platform(), tenant.id, user.claims.sub)
        .await?
        .is_none()
    {
        // Recorded in the tenant: someone signed in on the portal tried to
        // open it.
        let email = platform::account(state.platform(), user.claims.sub)
            .await?
            .map(|a| a.email);
        crate::audit::events::tenant_refused(tenant.db(), email.as_deref(), "not_member").await?;
        return Ok(denied());
    }
    // Without a browser state (a bookmarked portal link) start at the
    // tenant, which sets one and comes back.
    let Some(browser_state) = query
        .state
        .as_deref()
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Ok(see_other(&format!("{}/login", tenant.base_url)));
    };
    let (token, token_hash) = new_single_use_token();
    platform::insert_handoff(
        state.platform(),
        &token_hash,
        user.claims.sub,
        tenant.id,
        &hash_token(browser_state),
    )
    .await?;
    Ok(see_other(&format!(
        "{}/auth/handoff?token={token}",
        tenant.base_url
    )))
}

// ---------------------------------------------------------------- invites

async fn accept_invite(
    req: HttpRequest,
    user: AuthUser<DefaultRole>,
    path: web::Path<i64>,
) -> AppResult {
    let state = state_of(&req)?;
    let db = state.platform();
    let account = signed_in_account(&state, &user).await?;
    if !account.is_verified {
        return Ok(see_other("/"));
    }
    let Some(invite) = platform::invites_for(db, &account.email)
        .await?
        .into_iter()
        .find(|i| i.id == *path)
    else {
        return Ok(see_other("/"));
    };
    let Some(tenant) = state.registry.by_id(invite.tenant_id).await? else {
        return Ok(see_other("/"));
    };

    if platform::member_profile(db, tenant.id, account.id)
        .await?
        .is_none()
    {
        // A profile with this address that no account owns any more (its
        // account was deleted) is taken over: the address is proven and the
        // tenant's admin invited it, and its history stays attached.
        let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
            .bind(&account.email)
            .fetch_optional(&tenant.db)
            .await?;
        let profile = match existing {
            Some(id)
                if platform::profile_account(db, tenant.id, id)
                    .await?
                    .is_none() =>
            {
                sqlx::query(
                    "UPDATE users SET role = ?, first_name = ?, last_name = ?, \
                     sessions_valid_after = ? WHERE id = ?",
                )
                .bind(&invite.role)
                .bind(&account.first_name)
                .bind(&account.last_name)
                .bind(chrono::Utc::now().timestamp())
                .bind(id)
                .execute(&tenant.db)
                .await?;
                crate::auth::invalidate_session_cache(id);
                id
            }
            Some(_) => return Ok(see_other("/?error=access_denied")),
            None => registry::insert_profile(&tenant.db, &account, &invite.role).await?,
        };
        platform::add_member(db, tenant.id, account.id, profile).await?;
        crate::audit::record(
            &tenant.db,
            crate::audit::Entry::access("member_joined")
                .by(profile)
                .on("users", profile)
                .data(json!({ "email": account.email, "role": invite.role })),
        )
        .await?;
    }
    platform::delete_invite(db, invite.id, tenant.id).await?;
    Ok(interstitial(&format!("{}/login", tenant.base_url)))
}

async fn decline_invite(
    req: HttpRequest,
    user: AuthUser<DefaultRole>,
    path: web::Path<i64>,
) -> AppResult {
    let state = state_of(&req)?;
    let account = signed_in_account(&state, &user).await?;
    if let Some(invite) = platform::invites_for(state.platform(), &account.email)
        .await?
        .into_iter()
        .find(|i| i.id == *path)
    {
        platform::delete_invite(state.platform(), invite.id, invite.tenant_id).await?;
        if let Some(tenant) = state.registry.by_id(invite.tenant_id).await? {
            crate::audit::record(
                &tenant.db,
                crate::audit::Entry::access("invite_declined")
                    .data(json!({ "email": account.email, "role": invite.role })),
            )
            .await?;
        }
    }
    Ok(see_other("/"))
}

// ------------------------------------------------------- account deletion

/// Why the portal account `account` may not be deleted, or `None`: it is the
/// only admin member of a tenant, which would be left with nobody to
/// administer it. Always `None` outside the portal.
///
/// # Errors
///
/// Database failures.
pub(crate) async fn deletion_refusal(
    req: &HttpRequest,
    account: i64,
) -> AppResult<Option<&'static str>> {
    if !matches!(super::site(req), Some(Site::Portal(_))) {
        return Ok(None);
    }
    let state = state_of(req)?;
    let admin_roles = (state.def.admin_roles)();
    for row in platform::memberships(state.platform(), account).await? {
        let Some(tenant) = state.registry.get(&row.slug).await? else {
            continue;
        };
        let Some(profile) = platform::member_profile(state.platform(), tenant.id, account).await?
        else {
            continue;
        };
        if !is_admin_profile(&tenant.db, profile, &admin_roles).await? {
            continue;
        }
        if !has_other_admin_member(&tenant, profile, &admin_roles).await? {
            return Ok(Some("last_tenant_admin"));
        }
    }
    Ok(None)
}

pub(crate) async fn is_admin_profile(
    db: &sqlx::SqlitePool,
    profile: i64,
    admin_roles: &[&str],
) -> AppResult<bool> {
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id = ?")
        .bind(profile)
        .fetch_optional(db)
        .await?;
    Ok(role.is_some_and(|r| admin_roles.contains(&r.as_str())))
}

/// Whether tenant `tenant` has an admin besides profile `except` who is
/// still a member (a profile whose account is gone administers nothing).
pub(crate) async fn has_other_admin_member(
    tenant: &super::TenantRef,
    except: i64,
    admin_roles: &[&str],
) -> AppResult<bool> {
    let profiles: Vec<(i64, String)> = sqlx::query_as("SELECT id, role FROM users WHERE id != ?")
        .bind(except)
        .fetch_all(&tenant.db)
        .await?;
    for (id, role) in profiles {
        if admin_roles.contains(&role.as_str())
            && platform::profile_account(&tenant.platform, tenant.id, id)
                .await?
                .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdomain_rules() {
        assert_eq!(slug_error("acme"), None);
        assert_eq!(slug_error("acme-gmbh-2"), None);
        assert_eq!(slug_error("ab"), Some("slug_invalid"));
        assert_eq!(slug_error(&"a".repeat(41)), Some("slug_invalid"));
        assert_eq!(slug_error("-acme"), Some("slug_invalid"));
        assert_eq!(slug_error("acme-"), Some("slug_invalid"));
        assert_eq!(slug_error("Acme"), Some("slug_invalid"));
        assert_eq!(slug_error("ac_me"), Some("slug_invalid"));
        assert_eq!(slug_error("ac.me"), Some("slug_invalid"));
        assert_eq!(slug_error("www"), Some("slug_reserved"));
        assert_eq!(slug_error("autodiscover"), Some("slug_reserved"));
        assert_eq!(slug_error("xn--80ak6aa92e"), Some("slug_reserved"));
    }
}
