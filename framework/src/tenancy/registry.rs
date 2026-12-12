//! The tenants' databases: where they live, opening, migrating and creating
//! them, and the cache of the active ones the middleware resolves hosts to.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use futures::future::BoxFuture;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use super::{TenantRef, platform};
use crate::error::{AppError, AppResult};

/// What a tenant profile's `password` holds: not an Argon2 hash, so nothing
/// ever verifies against it. Nobody signs in on a tenant host.
pub(crate) const UNUSABLE_PASSWORD: &str = "!";

/// Where tenant databases live.
pub(crate) enum Storage {
    /// `<dir>/<tenant id>.db`.
    Dir(PathBuf),
    /// One in-memory database per tenant, kept for the registry's lifetime
    /// (`TestApp`).
    Memory(Mutex<HashMap<i64, SqlitePool>>),
}

/// Creates a tenant database's tables without migrations — `TestApp` apps
/// that have none.
pub(crate) type SchemaHook =
    Arc<dyn Fn(SqlitePool) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// How a tenant database gets its schema.
pub(crate) enum Schema {
    Migrator(Arc<Migrator>),
    Hook(SchemaHook),
}

pub(crate) struct TenantRegistry {
    pub(crate) platform: SqlitePool,
    storage: Storage,
    schema: Option<Schema>,
    /// The app's starter data for every new tenant (`Tenancy::on_provision`).
    on_provision: Option<super::ProvisionFn>,
    /// Active tenants by slug. Only active tenants are ever cached; unknown
    /// slugs are not (a stream of random subdomains must not grow it).
    cache: RwLock<HashMap<String, Arc<TenantRef>>>,
    /// Tenants whose database failed to migrate at boot: logged once, then
    /// served as unknown rather than with a schema the code doesn't expect.
    unavailable: Mutex<HashSet<i64>>,
    protocol: String,
    /// `DOMAIN` as configured, port included (`app.localhost:8080`).
    domain: String,
    /// Every tenant database gets the audit log's chain.
    audit: bool,
}

/// The registry `tenancy::tenants()` reads — set once by `FrameworkApp::run`.
static REGISTRY: OnceLock<Arc<TenantRegistry>> = OnceLock::new();

pub(crate) fn install_global(registry: Arc<TenantRegistry>) {
    let _ = REGISTRY.set(registry);
}

/// Every active tenant, with its database — for cron jobs and commands,
/// which serve no request to take a tenant from:
///
/// ```ignore
/// for tenant in full_stack_engine::tenancy::tenants().await? {
///     remind_overdue(tenant.db(), tenant.base_url()).await?;
/// }
/// ```
///
/// # Errors
///
/// When the app has no tenancy, or the platform database can't be read.
pub async fn tenants() -> AppResult<Vec<Arc<TenantRef>>> {
    let registry = REGISTRY
        .get()
        .ok_or_else(|| AppError::Internal("tenancy::tenants() needs an app with tenancy".into()))?;
    registry.all().await
}

impl TenantRegistry {
    pub(crate) fn new(
        platform: SqlitePool,
        storage: Storage,
        schema: Option<Schema>,
        protocol: &str,
        domain: &str,
    ) -> Self {
        Self {
            platform,
            storage,
            schema,
            on_provision: None,
            cache: RwLock::new(HashMap::new()),
            unavailable: Mutex::new(HashSet::new()),
            protocol: protocol.to_string(),
            domain: domain.to_string(),
            audit: false,
        }
    }

    /// The same registry, running `hook` for every new tenant.
    pub(crate) fn with_on_provision(mut self, hook: Option<super::ProvisionFn>) -> Self {
        self.on_provision = hook;
        self
    }

    /// Gives every tenant database the audit log's chain.
    pub(crate) fn with_audit(mut self, on: bool) -> Self {
        self.audit = on;
        self
    }

    /// The app's `on_provision`, on a new tenant's database.
    async fn run_on_provision(&self, pool: &SqlitePool, slug: &str, name: &str) -> AppResult<()> {
        match &self.on_provision {
            Some(hook) => {
                hook(super::ProvisionCx {
                    db: pool.clone(),
                    slug: slug.to_string(),
                    name: name.to_string(),
                })
                .await
            }
            None => Ok(()),
        }
    }

    /// `DOMAIN` as configured (port included) — what a new tenant's
    /// subdomain is shown in front of.
    pub(crate) fn domain(&self) -> &str {
        &self.domain
    }

    /// `PROTOCOL://DOMAIN`.
    pub(crate) fn portal_url(&self) -> String {
        format!("{}://{}", self.protocol, self.domain)
    }

    /// `PROTOCOL://<slug>.DOMAIN`.
    pub(crate) fn tenant_url(&self, slug: &str) -> String {
        format!("{}://{slug}.{}", self.protocol, self.domain)
    }

    /// The active tenant `slug`, opened. `None` for unknown, provisioning
    /// and unavailable tenants alike.
    ///
    /// # Errors
    ///
    /// When the platform database can't be read.
    pub(crate) async fn get(&self, slug: &str) -> AppResult<Option<Arc<TenantRef>>> {
        if let Some(tenant) = self
            .cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slug)
        {
            return Ok(Some(tenant.clone()));
        }
        let Some(row) = platform::active_tenant(&self.platform, slug).await? else {
            return Ok(None);
        };
        if self.is_unavailable(row.id) {
            return Ok(None);
        }
        let tenant = self.tenant_ref(&row, self.pool(row.id)?);
        self.cache
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(row.slug.clone(), tenant.clone());
        Ok(Some(tenant))
    }

    /// The active tenant with id `id`.
    ///
    /// # Errors
    ///
    /// When the platform database can't be read.
    pub(crate) async fn by_id(&self, id: i64) -> AppResult<Option<Arc<TenantRef>>> {
        let slug: Option<String> =
            sqlx::query_scalar("SELECT slug FROM tenants WHERE id = ? AND status = 'active'")
                .bind(id)
                .fetch_optional(&self.platform)
                .await?;
        match slug {
            Some(slug) => self.get(&slug).await,
            None => Ok(None),
        }
    }

    /// Every active, available tenant.
    ///
    /// # Errors
    ///
    /// When the platform database can't be read.
    pub(crate) async fn all(&self) -> AppResult<Vec<Arc<TenantRef>>> {
        let mut out = Vec::new();
        for row in platform::active_tenants(&self.platform).await? {
            if let Some(tenant) = self.get(&row.slug).await? {
                out.push(tenant);
            }
        }
        Ok(out)
    }

    fn tenant_ref(&self, row: &platform::TenantRow, db: SqlitePool) -> Arc<TenantRef> {
        Arc::new(TenantRef {
            id: row.id,
            slug: row.slug.clone(),
            name: row.name.clone(),
            db,
            platform: self.platform.clone(),
            base_url: self.tenant_url(&row.slug),
            portal_url: self.portal_url(),
        })
    }

    fn is_unavailable(&self, id: i64) -> bool {
        self.unavailable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&id)
    }

    /// Tenant `id`'s pool. Lazy: nothing connects until it is used.
    fn pool(&self, id: i64) -> AppResult<SqlitePool> {
        match &self.storage {
            Storage::Dir(dir) => {
                std::fs::create_dir_all(dir)
                    .map_err(|e| AppError::Internal(format!("creating {}: {e}", dir.display())))?;
                let options = crate::tune_sqlite(
                    SqliteConnectOptions::new()
                        .filename(dir.join(format!("{id}.db")))
                        .create_if_missing(true),
                );
                // Small and lazy: a tenant that is idle holds no connection,
                // and a busy one gets five (SQLite has one writer anyway).
                Ok(SqlitePoolOptions::new()
                    .max_connections(5)
                    .min_connections(0)
                    .idle_timeout(Some(std::time::Duration::from_secs(300)))
                    .connect_lazy_with(options))
            }
            Storage::Memory(pools) => {
                let mut pools = pools.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(pool) = pools.get(&id) {
                    return Ok(pool.clone());
                }
                // Each parse of `sqlite::memory:` is its own database, alive
                // while one connection is: one connection, never retired.
                let options = SqliteConnectOptions::from_str("sqlite::memory:")
                    .map_err(|e| AppError::Internal(e.to_string()))?
                    .foreign_keys(true);
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .min_connections(1)
                    .idle_timeout(None)
                    .max_lifetime(None)
                    .connect_lazy_with(options);
                pools.insert(id, pool.clone());
                Ok(pool)
            }
        }
    }

    /// Brings tenant `pool` to the app's schema.
    async fn migrate(&self, pool: &SqlitePool) -> Result<(), String> {
        match &self.schema {
            Some(Schema::Migrator(migrator)) => crate::migrate_on(pool, migrator).await?,
            Some(Schema::Hook(hook)) => hook(pool.clone()).await?,
            None => {}
        }
        if self.audit {
            crate::audit::ensure_schema(pool)
                .await
                .map_err(|e| format!("creating the audit log: {e}"))?;
        }
        Ok(())
    }

    /// Migrates every active tenant's database. One that fails is logged and
    /// left out until the next boot — the others keep working.
    pub(crate) async fn migrate_all(&self) -> AppResult<()> {
        for row in platform::active_tenants(&self.platform).await? {
            let pool = self.pool(row.id)?;
            if let Err(err) = self.migrate(&pool).await {
                tracing::error!(
                    tenant.id = row.id,
                    tenant.slug = %row.slug,
                    error = %err,
                    "migrating a tenant database failed; the tenant is unavailable until fixed"
                );
                self.unavailable
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(row.id);
            }
        }
        Ok(())
    }

    /// Creates tenant `slug`: the platform row, its database, the founder's
    /// profile with `role`, the founder's membership — then activates it.
    /// Undone completely when any step fails. `Ok(None)` when the slug is
    /// taken.
    ///
    /// # Errors
    ///
    /// Database or migration failures (after undoing what was done).
    pub(crate) async fn provision(
        &self,
        slug: &str,
        name: &str,
        founder: &platform::Account,
        role: &str,
    ) -> AppResult<Option<Arc<TenantRef>>> {
        let Some(id) = platform::insert_tenant(&self.platform, slug, name, founder.id).await?
        else {
            return Ok(None);
        };
        match self.build(id, slug, name, founder, role).await {
            Ok(()) => {
                platform::activate_tenant(&self.platform, id).await?;
                self.get(slug).await
            }
            Err(err) => {
                self.discard(id).await;
                Err(err)
            }
        }
    }

    /// A tenant with no members — `TestApp::tenant`.
    ///
    /// # Errors
    ///
    /// A taken slug, database or migration failures.
    pub(crate) async fn create_bare(&self, slug: &str, name: &str) -> AppResult<Arc<TenantRef>> {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO tenants (slug, name, status) VALUES (?, ?, 'provisioning') RETURNING id",
        )
        .bind(slug)
        .bind(name)
        .fetch_one(&self.platform)
        .await?;
        let pool = self.pool(id)?;
        let built = async {
            self.migrate(&pool)
                .await
                .map_err(|e| AppError::Internal(format!("migrating the tenant database: {e}")))?;
            self.run_on_provision(&pool, slug, name).await
        };
        if let Err(err) = built.await {
            self.discard(id).await;
            return Err(err);
        }
        platform::activate_tenant(&self.platform, id).await?;
        self.get(slug)
            .await?
            .ok_or_else(|| AppError::Internal("the new tenant is not active".into()))
    }

    async fn build(
        &self,
        id: i64,
        slug: &str,
        name: &str,
        founder: &platform::Account,
        role: &str,
    ) -> AppResult<()> {
        let pool = self.pool(id)?;
        self.migrate(&pool)
            .await
            .map_err(|e| AppError::Internal(format!("migrating the new tenant database: {e}")))?;
        let profile = insert_profile(&pool, founder, role).await?;
        platform::add_member(&self.platform, id, founder.id, profile).await?;
        self.run_on_provision(&pool, slug, name).await
    }

    /// Removes a tenant that never became active: its row (and with it any
    /// membership), its pool, its files.
    async fn discard(&self, id: i64) {
        if let Err(err) = platform::delete_tenant(&self.platform, id).await {
            tracing::error!(tenant.id = id, error = %err, "removing a failed tenant's row failed");
        }
        match &self.storage {
            Storage::Memory(pools) => {
                pools
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
            }
            Storage::Dir(dir) => {
                for suffix in ["db", "db-wal", "db-shm"] {
                    let path = dir.join(format!("{id}.{suffix}"));
                    if path.exists()
                        && let Err(err) = std::fs::remove_file(&path)
                    {
                        tracing::error!(path = %path.display(), error = %err, "removing a failed tenant's file failed");
                    }
                }
            }
        }
    }
}

/// Inserts `account`'s profile into a tenant database's `users` table with
/// `role`, returning its id. The password is unusable on purpose.
///
/// # Errors
///
/// Database errors.
pub(crate) async fn insert_profile(
    db: &SqlitePool,
    account: &platform::Account,
    role: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO users (email, password, role, first_name, last_name, is_verified) \
         VALUES (?, ?, ?, ?, ?, 1) RETURNING id",
    )
    .bind(&account.email)
    .bind(UNUSABLE_PASSWORD)
    .bind(role)
    .bind(&account.first_name)
    .bind(&account.last_name)
    .fetch_one(db)
    .await
}
