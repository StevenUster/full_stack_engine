//! Multi-tenancy: one `SQLite` database per tenant, picked by the request's
//! subdomain, and a portal on the root domain that holds the accounts.
//!
//! ```ignore
//! FrameworkApp::new()
//!     .tenancy(Tenancy::subdomain::<AppRole>())   // instead of auth_module::module
//!     .models::<AppRole>()
//!     .migrator(sqlx::migrate!())
//! ```
//!
//! - `DOMAIN` is the **portal**: registration, login, password reset and the
//!   account settings (the auth module's flows, on the platform database),
//!   the list of the account's tenants, signing up a new tenant and accepting
//!   invitations. Its database (`PLATFORM_DATABASE_URL`) holds the accounts,
//!   the tenants and who belongs to which.
//! - `<slug>.DOMAIN` is a **tenant**: everything the app declares, on that
//!   tenant's own database (`TENANTS_DIR/<id>.db`, the app's migrations).
//!   Its `users` table keeps one profile per member (role, the target of the
//!   app's foreign keys); nobody signs in there with a password.
//!
//! Signing in happens once, in the portal; a tenant's `/login` fetches a
//! single-use ticket from the portal and turns it into that tenant's own
//! session (see `tenant_auth`). Sessions are bound to their site (a JWT
//! audience), and a tenant session also dies with the account's portal
//! session (logout, password reset, deletion). Handlers reach the right
//! database through [`RequestDb::db`] (`req.db()`); `AppData::db` is a closed,
//! empty database in an app with tenancy, so code that still uses it fails
//! instead of touching the wrong data. See `docs/tenancy.md`.

pub(crate) mod host;
pub(crate) mod platform;
pub(crate) mod portal;
pub(crate) mod registry;
pub(crate) mod tenant_auth;

use std::sync::Arc;

use actix_web::{HttpMessage as _, HttpRequest, web};
use sqlx::SqlitePool;

use crate::structs::Role;

pub use registry::tenants;

/// Which site a request is for — put into the request's extensions by the
/// tenancy middleware. Absent in an app without tenancy.
#[derive(Clone)]
pub enum Site {
    Portal(Arc<PortalRef>),
    Tenant(Arc<TenantRef>),
}

/// The portal: the platform database and the portal's own URL.
pub struct PortalRef {
    pub(crate) db: SqlitePool,
    pub(crate) base_url: String,
}

/// One active tenant: its identity, its database, its URL.
pub struct TenantRef {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub(crate) db: SqlitePool,
    pub(crate) platform: SqlitePool,
    pub(crate) base_url: String,
    pub(crate) portal_url: String,
}

impl TenantRef {
    /// The tenant's database.
    #[must_use]
    pub fn db(&self) -> &SqlitePool {
        &self.db
    }

    /// `https://<slug>.<DOMAIN>` — for links in mail and other places with
    /// no request to take the URL from.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Site {
    /// The site's database: the platform's for the portal, the tenant's own
    /// for a tenant.
    #[must_use]
    pub fn db(&self) -> &SqlitePool {
        match self {
            Site::Portal(portal) => &portal.db,
            Site::Tenant(tenant) => &tenant.db,
        }
    }

    /// The site's URL, without a trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str {
        match self {
            Site::Portal(portal) => &portal.base_url,
            Site::Tenant(tenant) => &tenant.base_url,
        }
    }

    /// The tenant, `None` on the portal.
    #[must_use]
    pub fn tenant(&self) -> Option<&Arc<TenantRef>> {
        match self {
            Site::Portal(_) => None,
            Site::Tenant(tenant) => Some(tenant),
        }
    }

    /// The session cache's key for this site: 0 for the portal (and for an
    /// app without tenancy), the tenant's id otherwise.
    pub(crate) fn cache_key(&self) -> u64 {
        match self {
            Site::Portal(_) => 0,
            Site::Tenant(tenant) => u64::try_from(tenant.id).unwrap_or(0),
        }
    }

    /// The JWT audience a session of this site carries: `t:<id>` for a
    /// tenant, none for the portal (whose tokens look like any app's).
    pub(crate) fn audience(&self) -> Option<String> {
        self.tenant().map(|tenant| audience(tenant.id))
    }
}

/// The JWT audience of tenant `id`'s sessions.
pub(crate) fn audience(tenant_id: i64) -> String {
    format!("t:{tenant_id}")
}

/// The request's [`Site`], `None` in an app without tenancy.
#[must_use]
pub fn site(req: &HttpRequest) -> Option<Site> {
    req.extensions().get::<Site>().cloned()
}

/// A `tenancy.<group>.<key>` text in the request's language, the key itself
/// when there is none — for messages shown on pages that every app shares
/// (`users`, `settings`), which can't look up `t.tenancy` themselves: apps
/// without tenancy don't have it.
pub(crate) fn text(req: &HttpRequest, group: &str, key: &str) -> String {
    req.app_data::<web::Data<crate::AppData>>()
        .and_then(|data| {
            data.locale(&data.request_lang(req))["tenancy"][group][key]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| key.to_string())
}

/// The database and URL a request belongs to — what handlers use instead of
/// `data.db` / `config.base_url()`, so the same code serves an app with and
/// without tenancy:
///
/// ```ignore
/// let notes = find!(Note, &req.db(), user_id == user.claims.sub).await?;
/// ```
pub trait RequestDb {
    /// The request's database: the tenant's in a tenant, the platform's on
    /// the portal, the app's only one without tenancy.
    fn db(&self) -> SqlitePool;
    /// The site's URL (`PROTOCOL://DOMAIN`, a tenant's own subdomain), no
    /// trailing slash — for absolute links, e.g. in mail.
    fn base_url(&self) -> String;
}

impl RequestDb for HttpRequest {
    /// # Panics
    ///
    /// Only in an actix app assembled by hand without [`crate::AppData`].
    fn db(&self) -> SqlitePool {
        if let Some(site) = self.extensions().get::<Site>() {
            return site.db().clone();
        }
        self.app_data::<web::Data<crate::AppData>>()
            .expect("req.db() needs the app's AppData")
            .db
            .clone()
    }

    /// # Panics
    ///
    /// As [`RequestDb::db`].
    fn base_url(&self) -> String {
        if let Some(site) = self.extensions().get::<Site>() {
            return site.base_url().to_string();
        }
        self.app_data::<web::Data<crate::AppData>>()
            .expect("req.base_url() needs the app's AppData")
            .config
            .base_url()
    }
}

/// Turns tenancy on — pass to [`crate::FrameworkApp::tenancy`]. `R` is the
/// app's role enum: a tenant's creator gets its first admin role, and
/// invitations offer its roles.
pub struct Tenancy {
    pub(crate) def: TenancyDef,
    pub(crate) on_provision: Option<ProvisionFn>,
}

/// What [`Tenancy::on_provision`] gets: the new tenant's database (migrated,
/// its founder's profile already in `users`) and who it is.
#[non_exhaustive]
pub struct ProvisionCx {
    pub db: sqlx::SqlitePool,
    pub slug: String,
    pub name: String,
}

pub(crate) type ProvisionFn = std::sync::Arc<
    dyn Fn(ProvisionCx) -> futures::future::BoxFuture<'static, crate::error::AppResult<()>>
        + Send
        + Sync,
>;

/// What the framework needs from the app's role type, without being
/// generic over it.
#[derive(Clone, Copy)]
pub(crate) struct TenancyDef {
    /// The tenant hosts' auth routes, for the app's roles.
    pub(crate) tenant_routes: fn(&mut web::ServiceConfig),
    /// `as_str()` of every admin role.
    pub(crate) admin_roles: fn() -> Vec<&'static str>,
    pub(crate) max_tenants_per_account: i64,
}

impl Tenancy {
    /// Tenants on subdomains of `DOMAIN`, the portal on `DOMAIN` itself.
    #[must_use]
    pub fn subdomain<R: Role>() -> Self {
        Self {
            def: TenancyDef {
                tenant_routes: tenant_auth::mount::<R>,
                admin_roles: admin_roles::<R>,
                max_tenants_per_account: 5,
            },
            on_provision: None,
        }
    }

    /// How many tenants one account may create (default 5).
    #[must_use]
    pub fn max_tenants_per_account(mut self, max: u32) -> Self {
        self.def.max_tenants_per_account = i64::from(max);
        self
    }

    /// Runs once for every new tenant, after its database is migrated and
    /// its founder's profile is in — the place for starter data every
    /// customer begins with (default roles, number ranges, …). An error
    /// undoes the signup: the tenant, its database and its slug are gone,
    /// and the founder sees the failure. `TestApp::tenant` runs it too.
    ///
    /// ```ignore
    /// .tenancy(Tenancy::subdomain::<AppRole>().on_provision(|cx| async move {
    ///     access::seed_starter_roles(&cx.db).await
    /// }))
    /// ```
    #[must_use]
    pub fn on_provision<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(ProvisionCx) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::AppResult<()>> + Send + 'static,
    {
        self.on_provision = Some(std::sync::Arc::new(move |cx| Box::pin(hook(cx))));
        self
    }
}

pub(crate) fn admin_roles<R: Role>() -> Vec<&'static str> {
    R::all()
        .iter()
        .filter(|role| role.is_admin())
        .map(Role::as_str)
        .collect()
}

/// Tenancy's settings, read from the environment at boot (only when the app
/// turned tenancy on) — kept out of [`crate::config::Config`], which apps
/// build by hand in tests.
#[derive(Clone, Debug)]
pub(crate) struct TenancyConfig {
    pub(crate) platform_database_url: String,
    pub(crate) tenants_dir: std::path::PathBuf,
    /// Tenants created per day by everyone together — the brake on a
    /// script registering accounts to create databases.
    pub(crate) signups_per_day: i64,
}

impl TenancyConfig {
    /// # Errors
    ///
    /// Every problem, one per line.
    pub(crate) fn from_env(cfg: &crate::config::Config) -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let mut problems = Vec::new();
        let platform_database_url =
            var("PLATFORM_DATABASE_URL").unwrap_or_else(|| "sqlite:./data/platform.db".into());
        let tenants_dir: std::path::PathBuf = var("TENANTS_DIR")
            .unwrap_or_else(|| "./data/tenants".into())
            .into();
        let signups_per_day = match var("TENANT_SIGNUPS_PER_DAY") {
            None => 50,
            Some(raw) => raw.trim().parse::<i64>().unwrap_or_else(|_| {
                problems.push(format!(
                    "TENANT_SIGNUPS_PER_DAY must be a whole number, got `{raw}`"
                ));
                0
            }),
        };
        if !platform_database_url.starts_with("sqlite:") {
            problems.push("PLATFORM_DATABASE_URL must be a sqlite: URL".to_string());
        }
        let file = |url: &str| -> std::path::PathBuf {
            url.trim_start_matches("sqlite:")
                .trim_start_matches("//")
                .split('?')
                .next()
                .unwrap_or_default()
                .into()
        };
        let platform_file = file(&platform_database_url);
        if platform_file == file(&cfg.database_url) {
            problems.push(
                "PLATFORM_DATABASE_URL must not be DATABASE_URL: that one is the app's schema \
                 database (for `fse migrate`), the platform database holds the accounts"
                    .to_string(),
            );
        }
        if platform_file.starts_with(&tenants_dir) {
            problems.push("PLATFORM_DATABASE_URL must not lie inside TENANTS_DIR".to_string());
        }
        if cfg.env != crate::Env::Dev && !cfg.email_verification_enabled {
            problems.push(
                "tenancy needs EMAIL_VERIFICATION_ENABLED=true outside development: invitations \
                 go to whoever owns an address, so addresses must be proven"
                    .to_string(),
            );
        }
        if problems.is_empty() {
            Ok(Self {
                platform_database_url,
                tenants_dir,
                signups_per_day,
            })
        } else {
            Err(problems.join("\n"))
        }
    }
}

/// What booting tenancy produced — handed to `into_stack` by
/// `FrameworkApp::run` and `TestApp`.
pub(crate) struct TenancyRuntime {
    pub(crate) registry: Arc<registry::TenantRegistry>,
    pub(crate) signups_per_day: i64,
}

/// Everything the tenancy routes and middleware share, in the app data.
pub(crate) struct TenancyState {
    pub(crate) def: TenancyDef,
    pub(crate) registry: Arc<registry::TenantRegistry>,
    pub(crate) portal: Arc<PortalRef>,
    pub(crate) signups_per_day: i64,
    /// `DOMAIN` without its port, lower-case: what hosts are matched against.
    pub(crate) domain_host: String,
    /// `PROTOCOL`, for the request's own origin.
    pub(crate) protocol: String,
}

impl TenancyState {
    pub(crate) fn new(
        def: TenancyDef,
        runtime: TenancyRuntime,
        cfg: &crate::config::Config,
    ) -> Self {
        let registry = runtime.registry;
        Self {
            def,
            portal: Arc::new(PortalRef {
                db: registry.platform.clone(),
                base_url: registry.portal_url(),
            }),
            registry,
            signups_per_day: runtime.signups_per_day,
            domain_host: host::normalize_host(&cfg.domain).unwrap_or_default(),
            protocol: cfg.protocol.clone(),
        }
    }

    pub(crate) fn platform(&self) -> &SqlitePool {
        &self.portal.db
    }
}
