//! Framework-owned runtime settings, and the admin settings page they are
//! changed on.
//!
//! Some switches belong to whoever operates the app, not to its code: they
//! are flipped at runtime, without a deploy, and must survive a restart. The
//! first is [maintenance mode](crate::maintenance). They live in one small
//! key/value table, `fse_settings`.
//!
//! The table belongs to the framework, not the app. It is created at boot
//! with `CREATE TABLE IF NOT EXISTS`, the way sqlx keeps its own
//! `_sqlx_migrations`, and never appears in the app's `src/models`, its
//! migrations or its query cache. `fse migrate` diffs the models against
//! the snapshot, never against the live database, so it never sees it.
//! Being in the app's database means a backup carries the settings with it.
//!
//! `GET /admin/settings` is the page (template `admin/settings`), guarded by
//! `admin_settings.read`; changing a setting needs `admin_settings.write`.
//! Admins hold both through `all`. The default theme renders the
//! maintenance section and then the `admin-settings-sections` slot, where an
//! app or module adds its own sections; their data comes through
//! [`crate::FrameworkApp::page_context`]`("admin/settings", ...)`.

use actix_web::{HttpRequest, web};
use serde_json::json;
use sqlx::SqlitePool;

use crate::RenderTplExt as _;
use crate::error::{AppError, AppResult};
use crate::maintenance::Maintenance;
use crate::models::CurrentUser;

/// May see the admin settings page.
pub const READ_PERMISSION: &str = "admin_settings.read";
/// May change admin settings — and, while maintenance mode is on, may keep
/// using the whole app (see [`crate::maintenance`]).
pub const WRITE_PERMISSION: &str = "admin_settings.write";

/// Creates the settings table if this database doesn't have it yet. Run at
/// boot after the app's migrations, and by `TestApp`.
pub(crate) async fn ensure_table(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS fse_settings (\
         key TEXT PRIMARY KEY NOT NULL, \
         value TEXT NOT NULL)",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The stored value of `key`, `None` when it was never set.
///
/// # Errors
///
/// Returns the database error if the read fails.
pub async fn get(db: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM fse_settings WHERE key = ?")
        .bind(key)
        .fetch_optional(db)
        .await
}

/// Stores `value` under `key`, replacing an earlier value.
///
/// # Errors
///
/// Returns the database error if the write fails.
pub async fn set(db: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO fse_settings (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(db)
    .await?;
    Ok(())
}

/// The admin settings routes. Mounted after the app's own routes (an app
/// route on the same path wins) and before the generated CRUD.
pub(crate) fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/admin/settings", web::get().to(page));
    cfg.route(
        "/admin/settings/maintenance",
        web::post().to(crate::maintenance::toggle),
    );
}

async fn page(
    req: HttpRequest,
    user: CurrentUser,
    maintenance: web::Data<Maintenance>,
) -> AppResult {
    if !user.has_permission(READ_PERMISSION) {
        return Err(AppError::NoAuth);
    }
    Ok(req
        .render_tpl(
            "admin/settings",
            &json!({
                "maintenance_enabled": maintenance.is_on().await,
                "can_write": user.has_permission(WRITE_PERMISSION),
            }),
        )
        .await)
}
