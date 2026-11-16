//! The platform database: opening and migrating it, and every query the
//! tenancy code runs against it. Plain bound-parameter SQL (`sqlx::query`):
//! these tables belong to the framework, not to the app's `#[model]`s.

use sqlx::SqlitePool;
use sqlx::migrate::Migrator;

/// The platform database's schema, embedded in the framework.
pub(crate) static MIGRATOR: Migrator = sqlx::migrate!("./platform_migrations");

/// How long a handoff ticket is valid.
pub(crate) const HANDOFF_TTL_SECS: i64 = 60;
/// How long an invitation is valid.
pub(crate) const INVITE_TTL_DAYS: i64 = 14;

pub(crate) fn now() -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

/// Opens (creating it if needed) and migrates the platform database.
///
/// # Errors
///
/// Any database or migration failure, as text for the boot error.
pub(crate) async fn open(url: &str) -> Result<SqlitePool, String> {
    let options = crate::sqlite_options(url).map_err(|e| format!("PLATFORM_DATABASE_URL: {e}"))?;
    if let Some(dir) = options.get_filename().parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(options.create_if_missing(true))
        .await
        .map_err(|e| format!("opening the platform database: {e}"))?;
    prepare(&pool).await?;
    Ok(pool)
}

/// Migrates a platform database that is already open — `open`'s second half,
/// and what `TestApp` runs on its in-memory one.
///
/// # Errors
///
/// As [`open`].
pub(crate) async fn prepare(pool: &SqlitePool) -> Result<(), String> {
    crate::migrate_on(pool, &MIGRATOR)
        .await
        .map_err(|e| format!("migrating the platform database: {e}"))?;
    crate::settings::ensure_table(pool)
        .await
        .map_err(|e| format!("creating fse_settings in the platform database: {e}"))
}

// ------------------------------------------------------------------ accounts

#[derive(sqlx::FromRow, Clone)]
pub(crate) struct Account {
    pub(crate) id: i64,
    pub(crate) email: String,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) is_verified: bool,
}

pub(crate) async fn account(db: &SqlitePool, id: i64) -> sqlx::Result<Option<Account>> {
    sqlx::query_as("SELECT id, email, first_name, last_name, is_verified FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
}

// ------------------------------------------------------------------- tenants

#[derive(sqlx::FromRow, Clone)]
pub(crate) struct TenantRow {
    pub(crate) id: i64,
    pub(crate) slug: String,
    pub(crate) name: String,
}

pub(crate) async fn active_tenant(db: &SqlitePool, slug: &str) -> sqlx::Result<Option<TenantRow>> {
    sqlx::query_as("SELECT id, slug, name FROM tenants WHERE slug = ? AND status = 'active'")
        .bind(slug)
        .fetch_optional(db)
        .await
}

pub(crate) async fn active_tenants(db: &SqlitePool) -> sqlx::Result<Vec<TenantRow>> {
    sqlx::query_as("SELECT id, slug, name FROM tenants WHERE status = 'active' ORDER BY id")
        .fetch_all(db)
        .await
}

/// Inserts a `provisioning` tenant. `None` when the slug is taken.
pub(crate) async fn insert_tenant(
    db: &SqlitePool,
    slug: &str,
    name: &str,
    created_by: i64,
) -> sqlx::Result<Option<i64>> {
    let inserted = sqlx::query_scalar(
        "INSERT INTO tenants (slug, name, status, created_by) VALUES (?, ?, 'provisioning', ?) \
         RETURNING id",
    )
    .bind(slug)
    .bind(name)
    .bind(created_by)
    .fetch_one(db)
    .await;
    match inserted {
        Ok(id) => Ok(Some(id)),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) async fn activate_tenant(db: &SqlitePool, id: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE tenants SET status = 'active' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub(crate) async fn delete_tenant(db: &SqlitePool, id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM tenants WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Tenants `account` created, in any state.
pub(crate) async fn count_created_by(db: &SqlitePool, account: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE created_by = ?")
        .bind(account)
        .fetch_one(db)
        .await
}

/// Tenants created by anyone since `since`.
pub(crate) async fn count_created_since(
    db: &SqlitePool,
    since: chrono::NaiveDateTime,
) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE created_at > ?")
        .bind(since)
        .fetch_one(db)
        .await
}

// ------------------------------------------------------------------- members

/// The active tenants `account` belongs to, by name.
pub(crate) async fn memberships(db: &SqlitePool, account: i64) -> sqlx::Result<Vec<TenantRow>> {
    sqlx::query_as(
        "SELECT t.id, t.slug, t.name FROM tenant_members m JOIN tenants t ON t.id = m.tenant_id \
         WHERE m.account_id = ? AND t.status = 'active' ORDER BY t.name COLLATE NOCASE",
    )
    .bind(account)
    .fetch_all(db)
    .await
}

/// `account`'s profile id in `tenant`, if a member.
pub(crate) async fn member_profile(
    db: &SqlitePool,
    tenant: i64,
    account: i64,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT tenant_user_id FROM tenant_members WHERE tenant_id = ? AND account_id = ?",
    )
    .bind(tenant)
    .bind(account)
    .fetch_optional(db)
    .await
}

/// The account behind profile `tenant_user_id` of `tenant`.
pub(crate) async fn profile_account(
    db: &SqlitePool,
    tenant: i64,
    tenant_user_id: i64,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT account_id FROM tenant_members WHERE tenant_id = ? AND tenant_user_id = ?",
    )
    .bind(tenant)
    .bind(tenant_user_id)
    .fetch_optional(db)
    .await
}

pub(crate) async fn add_member(
    db: &SqlitePool,
    tenant: i64,
    account: i64,
    tenant_user_id: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO tenant_members (tenant_id, account_id, tenant_user_id) VALUES (?, ?, ?)",
    )
    .bind(tenant)
    .bind(account)
    .bind(tenant_user_id)
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn remove_member_profile(
    db: &SqlitePool,
    tenant: i64,
    tenant_user_id: i64,
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM tenant_members WHERE tenant_id = ? AND tenant_user_id = ?")
        .bind(tenant)
        .bind(tenant_user_id)
        .execute(db)
        .await?;
    Ok(())
}

// ------------------------------------------------------------------ handoffs

pub(crate) async fn insert_handoff(
    db: &SqlitePool,
    token_hash: &str,
    account: i64,
    tenant: i64,
    state_hash: &str,
) -> sqlx::Result<()> {
    // Expired tickets are swept on the way, so the table stays small without
    // a cron job.
    sqlx::query("DELETE FROM tenant_handoffs WHERE expires_at <= ?")
        .bind(now())
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO tenant_handoffs (token_hash, account_id, tenant_id, state_hash, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(token_hash)
    .bind(account)
    .bind(tenant)
    .bind(state_hash)
    .bind(now() + chrono::Duration::seconds(HANDOFF_TTL_SECS))
    .execute(db)
    .await?;
    Ok(())
}

/// Takes the ticket: deleted in the same statement that reads it, so it
/// works once. `(account, state_hash)` when it exists, is for `tenant` and
/// has not expired.
pub(crate) async fn consume_handoff(
    db: &SqlitePool,
    token_hash: &str,
    tenant: i64,
) -> sqlx::Result<Option<(i64, String)>> {
    sqlx::query_as(
        "DELETE FROM tenant_handoffs WHERE token_hash = ? AND tenant_id = ? AND expires_at > ? \
         RETURNING account_id, state_hash",
    )
    .bind(token_hash)
    .bind(tenant)
    .bind(now())
    .fetch_optional(db)
    .await
}

// ------------------------------------------------------------------- invites

#[derive(sqlx::FromRow)]
pub(crate) struct InviteForAccount {
    pub(crate) id: i64,
    pub(crate) tenant_id: i64,
    pub(crate) tenant_name: String,
    pub(crate) role: String,
}

#[derive(sqlx::FromRow)]
pub(crate) struct PendingInvite {
    pub(crate) id: i64,
    pub(crate) email: String,
    pub(crate) role: String,
    pub(crate) expires_at: chrono::NaiveDateTime,
}

/// Creates the invitation, or renews one to the same address.
pub(crate) async fn upsert_invite(
    db: &SqlitePool,
    tenant: i64,
    email: &str,
    role: &str,
    invited_by: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO tenant_invites (tenant_id, email, role, invited_by, expires_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(tenant_id, email) DO UPDATE SET role = excluded.role, \
         invited_by = excluded.invited_by, expires_at = excluded.expires_at, \
         created_at = CURRENT_TIMESTAMP",
    )
    .bind(tenant)
    .bind(email)
    .bind(role)
    .bind(invited_by)
    .bind(now() + chrono::Duration::days(INVITE_TTL_DAYS))
    .execute(db)
    .await?;
    Ok(())
}

/// Invitations created or renewed for `tenant` since `since` — the daily cap.
pub(crate) async fn count_invites_since(
    db: &SqlitePool,
    tenant: i64,
    since: chrono::NaiveDateTime,
) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM tenant_invites WHERE tenant_id = ? AND created_at > ?")
        .bind(tenant)
        .bind(since)
        .fetch_one(db)
        .await
}

/// The unexpired invitations to `email`, into active tenants.
pub(crate) async fn invites_for(
    db: &SqlitePool,
    email: &str,
) -> sqlx::Result<Vec<InviteForAccount>> {
    sqlx::query_as(
        "SELECT i.id, i.tenant_id, t.name AS tenant_name, i.role FROM tenant_invites i \
         JOIN tenants t ON t.id = i.tenant_id \
         WHERE i.email = ? AND i.expires_at > ? AND t.status = 'active' ORDER BY t.name",
    )
    .bind(email)
    .bind(now())
    .fetch_all(db)
    .await
}

/// A tenant's invitations that are still open, newest first.
pub(crate) async fn pending_invites(
    db: &SqlitePool,
    tenant: i64,
) -> sqlx::Result<Vec<PendingInvite>> {
    sqlx::query_as(
        "SELECT id, email, role, expires_at FROM tenant_invites \
         WHERE tenant_id = ? AND expires_at > ? ORDER BY created_at DESC",
    )
    .bind(tenant)
    .bind(now())
    .fetch_all(db)
    .await
}

pub(crate) async fn delete_invite(db: &SqlitePool, id: i64, tenant: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM tenant_invites WHERE id = ? AND tenant_id = ?")
        .bind(id)
        .bind(tenant)
        .execute(db)
        .await?;
    Ok(())
}
