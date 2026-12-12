//! Maintenance mode: the app stops taking changes while an operator deploys,
//! migrates or restores a backup.
//!
//! The procedure it exists for: turn it on, take a backup, deploy, check,
//! turn it off. Nothing a visitor does between the backup and the end of
//! the deployment can then be lost by restoring that backup. A backup taken
//! *before* turning it on has no such guarantee.
//!
//! While it is on, every request gets a `503` maintenance page (template
//! `maintenance`, with `Retry-After`), except:
//!
//! - users with `admin_settings.write` (admins, through `all`), for whom
//!   everything works as usual. Pages they see carry `maintenance_mode:
//!   true`, so the theme can show a banner reminding them to turn it off.
//! - `/login` and `/logout`, so an admin can sign in;
//! - `/healthz` and `/readyz`: a container's health check must keep passing,
//!   or a rolling update would fail and roll back;
//! - reads (`GET`/`HEAD`) of `/api/...`, `/uploads/...` and the theme's
//!   static assets: an external site reading the public API keeps working,
//!   and the maintenance page keeps its styling.
//!
//! Cron jobs are skipped while it is on: a job writing rows or sending mail
//! during the window would do work a restore then forgets, and do it again
//! on its next run.
//!
//! The switch is stored in the database ([`crate::settings`], key
//! `maintenance_mode`), not in memory. The new container of a rolling
//! update therefore starts in maintenance mode, both containers of the
//! update agree on it, and a restored backup has it on as well. Each
//! process re-reads it at most every [`CACHE_TTL`].
//!
//! Turn it on and off on `/admin/settings`, or from a shell with the
//! built-in command: `./app maintenance on|off|status`.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::{Method, header};
use actix_web::middleware::Next;
use actix_web::{FromRequest as _, HttpMessage as _, HttpRequest, HttpResponse, web};
use serde::Deserialize;
use sqlx::SqlitePool;
use tracing::{error, info};

use crate::error::{AppError, AppResult, ErrorContext as _};
use crate::models::CurrentUser;
use crate::settings::WRITE_PERMISSION;
use crate::{AppData, Env, RenderTplExt as _};

/// The settings key holding the switch (`"on"`, anything else is off).
const KEY: &str = "maintenance_mode";

/// How long a process trusts the switch it last read. A change made by
/// another process (the other container of a rolling update, or the
/// `maintenance` command) takes effect here within this time; a change made
/// through this process's own page takes effect at once.
pub const CACHE_TTL: Duration = Duration::from_secs(2);

/// What browsers and crawlers are told to wait before retrying, in seconds.
const RETRY_AFTER_SECS: &str = "120";

/// The switch for one database, with its short-lived cache. One per app,
/// shared by every worker (in the app data as `web::Data<Maintenance>`).
pub struct Maintenance {
    db: SqlitePool,
    cached: Mutex<Option<(bool, Instant)>>,
}

impl Maintenance {
    #[must_use]
    pub fn new(db: SqlitePool) -> Self {
        Self {
            db,
            cached: Mutex::new(None),
        }
    }

    /// Whether maintenance mode is on.
    ///
    /// If the database can't be read, the failure is logged and the last
    /// known state is used (off if there is none): a database that can't
    /// answer a one-row read can't serve the app either, and the error
    /// pages that follow say more than a maintenance page would.
    pub async fn is_on(&self) -> bool {
        let last = *self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((on, read_at)) = last
            && read_at.elapsed() < CACHE_TTL
        {
            return on;
        }
        match crate::settings::get(&self.db, KEY).await {
            Ok(value) => {
                let on = value.as_deref() == Some("on");
                self.remember(on);
                on
            }
            Err(err) => {
                error!(error = %err, "reading the maintenance mode switch failed");
                last.is_some_and(|(on, _)| on)
            }
        }
    }

    /// Turns maintenance mode on or off, effective at once in this process.
    ///
    /// # Errors
    ///
    /// Returns the database error if the write fails; the switch is then
    /// unchanged.
    pub async fn set(&self, on: bool) -> Result<(), sqlx::Error> {
        crate::settings::set(&self.db, KEY, if on { "on" } else { "off" }).await?;
        self.remember(on);
        Ok(())
    }

    fn remember(&self, on: bool) {
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) = Some((on, Instant::now()));
    }
}

/// Put into a request's extensions when it is served while maintenance
/// mode is on; [`crate::AppData::inject_request_context`] turns it into
/// `maintenance_mode: true` for the theme.
#[derive(Clone, Copy)]
pub(crate) struct Active;

/// The middleware. Registered innermost, so the request's path is already
/// normalized and stripped of a language prefix, and the maintenance page
/// still passes through CSP, compression and the request span.
pub(crate) async fn middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    // Absent only in an app assembled by hand, which has no switch.
    let Some(state) = req.app_data::<web::Data<Maintenance>>().cloned() else {
        return next
            .call(req)
            .await
            .map(ServiceResponse::map_into_left_body);
    };
    if !state.is_on().await {
        return next
            .call(req)
            .await
            .map(ServiceResponse::map_into_left_body);
    }
    req.extensions_mut().insert(Active);
    if always_open(&req) || may_bypass(req.request()).await {
        return next
            .call(req)
            .await
            .map(ServiceResponse::map_into_left_body);
    }
    let (http_req, _payload) = req.into_parts();
    let res = maintenance_page(&http_req).await;
    Ok(ServiceResponse::new(http_req, res).map_into_right_body())
}

/// Requests served even to visitors while maintenance mode is on.
fn always_open(req: &ServiceRequest) -> bool {
    let path = req.path();
    if matches!(path, "/healthz" | "/readyz" | "/login" | "/logout") {
        return true;
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return false;
    }
    if path == "/api" || path.starts_with("/api/") || path.starts_with("/uploads/") {
        return true;
    }
    req.app_data::<web::Data<AppData>>().is_some_and(|data| {
        data.themes.asset(path).is_some() || (data.env == Env::Dev && is_dev_server_asset(path))
    })
}

/// What a theme dev server serves to a page in `ENV=dev` (Vite's client
/// and modules), which the built theme doesn't have.
fn is_dev_server_asset(path: &str) -> bool {
    ["/@", "/_astro/", "/src/", "/node_modules/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// A signed-in user (valid, unrevoked session) who may change admin
/// settings. With tenancy that is the platform operator on the portal only:
/// a tenant's admin administers one tenant, not the platform.
async fn may_bypass(req: &HttpRequest) -> bool {
    match crate::tenancy::site(req) {
        None => CurrentUser::extract(req)
            .await
            .is_ok_and(|user| user.has_permission(WRITE_PERMISSION)),
        Some(crate::tenancy::Site::Portal(_)) => {
            crate::auth::AuthUser::<crate::structs::DefaultRole>::extract(req)
                .await
                .is_ok_and(|user| crate::structs::Role::is_admin(&user.claims.role))
        }
        Some(crate::tenancy::Site::Tenant(_)) => false,
    }
}

/// `503` with the theme's `maintenance` page, or a plain-text notice when
/// the active theme has none (one built before maintenance mode existed).
async fn maintenance_page(req: &HttpRequest) -> HttpResponse {
    let has_template = req
        .app_data::<web::Data<AppData>>()
        .is_some_and(|data| data.tera.get_template("maintenance").is_ok());
    let mut res = if has_template {
        req.render_tpl("maintenance", &serde_json::json!({})).await
    } else {
        HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .body("This site is undergoing maintenance. Please try again in a few minutes.")
    };
    if res.status().is_success() {
        *res.status_mut() = actix_web::http::StatusCode::SERVICE_UNAVAILABLE;
    }
    let headers = res.headers_mut();
    headers.insert(
        header::RETRY_AFTER,
        header::HeaderValue::from_static(RETRY_AFTER_SECS),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

#[derive(Deserialize)]
pub(crate) struct ToggleForm {
    enabled: String,
}

/// `POST /admin/settings/maintenance` with `enabled=1|0`.
pub(crate) async fn toggle(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: CurrentUser,
    state: web::Data<Maintenance>,
    form: web::Form<ToggleForm>,
) -> AppResult {
    if !user.has_permission(WRITE_PERMISSION) {
        return Err(AppError::NoAuth);
    }
    let on = match form.enabled.as_str() {
        "1" => true,
        "0" => false,
        _ => return Err(AppError::BadRequest("enabled must be 1 or 0".into())),
    };
    state.set(on).await.context("switching maintenance mode")?;
    crate::audit::record(
        &crate::tenancy::RequestDb::db(&req),
        crate::audit::Entry::system("maintenance")
            .by(user.id())
            .data(serde_json::json!({ "enabled": on })),
    )
    .await?;
    info!(
        user.id = user.id(),
        enabled = on,
        "maintenance mode switched"
    );
    Ok(HttpResponse::SeeOther()
        .append_header((
            header::LOCATION,
            format!("{}/admin/settings", data.lang_prefix(&req)),
        ))
        .finish())
}

/// `./app maintenance on|off|status` — for a deploy script, or when no admin
/// can sign in.
pub(crate) fn command(ctx: crate::modules::CommandCtx) -> CommandResult {
    Box::pin(async move {
        // With tenancy the switch lives in the platform database.
        let state = Maintenance::new(ctx.platform_db().clone());
        match ctx.args.first().map(String::as_str) {
            Some("on") => {
                state.set(true).await?;
                println!("Maintenance mode is on.");
            }
            Some("off") => {
                state.set(false).await?;
                println!("Maintenance mode is off.");
            }
            None | Some("status") => {
                let on = state.is_on().await;
                println!("Maintenance mode is {}.", if on { "on" } else { "off" });
            }
            Some(other) => {
                return Err(format!("unknown argument `{other}`: use on, off or status").into());
            }
        }
        Ok(())
    })
}

type CommandResult =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>>>;

/// The switch the cron runner consults. Set once by `FrameworkApp::run`; a
/// process that never set it (a test) runs its jobs unconditionally.
static CRON_GATE: OnceLock<web::Data<Maintenance>> = OnceLock::new();

pub(crate) fn gate_cron_jobs(state: web::Data<Maintenance>) {
    let _ = CRON_GATE.set(state);
}

/// True when maintenance mode is on and cron jobs must not run.
pub(crate) async fn cron_paused() -> bool {
    match CRON_GATE.get() {
        Some(state) => state.is_on().await,
        None => false,
    }
}
