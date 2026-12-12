//! The audit log: who changed what, who came in, what the system did — in
//! a tamper-evident chain, one per database (each tenant's, the app's, the
//! platform's for accounts).
//!
//! Opt-in: [`crate::FrameworkApp::audit_log`]. Then
//!
//! - every generated create, update, delete, row action and link change is
//!   recorded with its field changes (old → new) — create/update/delete/link
//!   in the same transaction as the change;
//! - the auth and tenancy flows record sign-ins (with address and browser),
//!   refused and failed attempts, sign-outs, invitations, removals and
//!   access-level changes;
//! - hand-written code records with [`record`] / [`record_in`].
//!
//! Secret-looking, hidden and json/blob columns never carry their values,
//! only that they changed. Page views are not recorded.
//!
//! The chain ([`chain`]): append-only by trigger, every entry hashed with
//! its predecessor, retention empties old content but keeps every entry's
//! skeleton, so the chain stays checkable ([`verify`]). Checkpoints signed
//! with `AUDIT_SIGNING_KEY` (never stored in the database) date it; the
//! digest mail fixes it outside the server. See `docs/audit.md`.

pub(crate) mod chain;
pub(crate) mod commands;
pub(crate) mod context;
pub(crate) mod events;
pub(crate) mod jobs;
pub(crate) mod routes;
mod sign;
pub mod verify;

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{Row as _, SqlitePool};

pub use chain::Kind;
pub use context::{Context, active, current, scope, system};
pub use sign::{SigningKey, fingerprint};
pub use verify::{Problem, Report};

use crate::error::AppResult;
use crate::models::{Db, DbConn};

/// The shortest retention an admin may set.
pub const MIN_RETENTION_DAYS: i64 = 90;
/// How long a shortened retention waits before it applies — so it can't be
/// used to wipe recent traces.
pub const RETENTION_DELAY_DAYS: i64 = 30;
/// May read the Protokoll (grantable).
pub const READ_PERMISSION: &str = "audit_log.read";

/// Turns the audit log on — [`crate::FrameworkApp::audit_log`].
#[derive(Debug, Clone)]
pub struct AuditLog {
    pub(crate) signing_key: Option<String>,
    pub(crate) checkpoint_every: Duration,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self {
            signing_key: None,
            checkpoint_every: Duration::from_secs(3600),
        }
    }
}

impl AuditLog {
    /// The signing key (base64 Ed25519 seed) instead of
    /// `AUDIT_SIGNING_KEY` — for tests.
    #[must_use]
    pub fn signing_key(mut self, seed: impl Into<String>) -> Self {
        self.signing_key = Some(seed.into());
        self
    }

    /// How often a checkpoint is signed (default hourly).
    #[must_use]
    pub fn checkpoint_every(mut self, every: Duration) -> Self {
        self.checkpoint_every = every;
        self
    }
}

/// The audit log of a running app: its key and settings.
#[derive(Debug)]
pub struct Audit {
    pub(crate) key: SigningKey,
    /// Every public key whose checkpoints count: the current one and
    /// `AUDIT_PREVIOUS_PUBLIC_KEYS`.
    pub(crate) known_keys: Vec<String>,
    /// `AUDIT_DIGEST_TO`: gets every chain's head daily.
    pub(crate) digest_to: Option<String>,
    pub(crate) checkpoint_every: Duration,
}

impl Audit {
    /// From the builder and the environment. Without a key outside dev
    /// (and outside tests, which pass one), the app doesn't boot.
    pub(crate) fn resolve(builder: AuditLog, dev: bool) -> Result<Self, String> {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let key = match builder.signing_key.or_else(|| var("AUDIT_SIGNING_KEY")) {
            Some(seed) => SigningKey::from_base64(&seed)?,
            None if dev => {
                tracing::warn!(
                    "AUDIT_SIGNING_KEY is not set: checkpoints are signed with a key made up for \
                     this run, which no later run can verify (`./app audit-keygen` makes one)"
                );
                SigningKey::generate().0
            }
            None => {
                return Err(
                    "the audit log needs AUDIT_SIGNING_KEY (base64 Ed25519 seed) — \
                     `./app audit-keygen` makes one; keep it out of the database and backups"
                        .to_string(),
                );
            }
        };
        let mut known_keys = vec![key.public_key().to_string()];
        known_keys.extend(
            var("AUDIT_PREVIOUS_PUBLIC_KEYS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string),
        );
        Ok(Self {
            key,
            known_keys,
            digest_to: var("AUDIT_DIGEST_TO"),
            checkpoint_every: builder.checkpoint_every,
        })
    }

    /// The public key (base64).
    #[must_use]
    pub fn public_key(&self) -> &str {
        self.key.public_key()
    }

    /// Checks the chain in `db` against this app's keys.
    ///
    /// # Errors
    ///
    /// The database error.
    pub async fn verify(&self, db: &Db) -> Result<Report, sqlx::Error> {
        verify::verify(db, &self.known_keys).await
    }

    /// Signs the chain's head in `db` with a checkpoint entry — unless the
    /// head already is one, or the chain is empty. Returns its `seq`.
    ///
    /// # Errors
    ///
    /// The database error.
    pub async fn checkpoint(&self, db: &Db, via: &str) -> AppResult<Option<i64>> {
        if !chain::has_schema(db).await? {
            return Ok(None);
        }
        let mut tx = fse_orm::begin_immediate(db).await?;
        let Some((head_seq, head_hash)) = chain::head(&mut tx).await? else {
            return Ok(None);
        };
        let head_is_checkpoint: bool = sqlx::query_scalar(
            "SELECT kind = 'chain' AND action = 'checkpoint' FROM fse_audit_log WHERE seq = ?",
        )
        .bind(head_seq)
        .fetch_one(&mut *tx)
        .await?;
        if head_is_checkpoint {
            return Ok(None);
        }
        let genesis: String = sqlx::query_scalar("SELECT hash FROM fse_audit_log WHERE seq = 1")
            .fetch_one(&mut *tx)
            .await?;
        let signed_at = chain::now();
        let message = sign::checkpoint_message(&genesis, head_seq, &head_hash, &signed_at);
        let content = chain::Content {
            action: "checkpoint".into(),
            via: via.into(),
            scopes: json!([]),
            data: json!({
                "chain": genesis,
                "head_seq": head_seq,
                "head_hash": head_hash,
                "signed_at": signed_at,
                "signature": self.key.sign(&message),
                "public_key": self.key.public_key(),
                "fingerprint": self.key.fingerprint(),
            }),
            ..chain::Content::default()
        };
        let (seq, _) = chain::append(&mut tx, Kind::Chain, &content).await?;
        tx.commit().await?;
        Ok(Some(seq))
    }
}

/// Creates the chain's table and triggers (and the settings table) in `db`.
pub(crate) async fn ensure_schema(db: &SqlitePool) -> Result<(), sqlx::Error> {
    crate::settings::ensure_table(db).await?;
    chain::ensure_schema(db).await
}

/// Who an entry is by.
#[derive(Debug, Clone)]
enum Actor {
    Nobody,
    /// A user of the database the entry goes into — name and e-mail are
    /// looked up there, as they are now.
    User(i64),
    Given {
        id: Option<i64>,
        name: Option<String>,
        email: Option<String>,
    },
}

/// One entry to record.
#[derive(Debug, Clone)]
pub struct Entry {
    kind: Kind,
    content: chain::Content,
    actor: Actor,
}

impl Entry {
    #[must_use]
    pub fn new(kind: Kind, action: impl Into<String>) -> Self {
        Self {
            kind,
            content: chain::Content {
                action: action.into(),
                scopes: json!([]),
                data: json!({}),
                ..chain::Content::default()
            },
            actor: Actor::Nobody,
        }
    }

    /// A record was created, changed, deleted, acted on or linked.
    #[must_use]
    pub fn change(action: impl Into<String>) -> Self {
        Self::new(Kind::Change, action)
    }

    /// Signing in and out, refused access, invitations, access levels.
    #[must_use]
    pub fn access(action: impl Into<String>) -> Self {
        Self::new(Kind::Access, action)
    }

    /// Settings, commands, provisioning, exports.
    #[must_use]
    pub fn system(action: impl Into<String>) -> Self {
        Self::new(Kind::System, action)
    }

    /// The record it is about.
    #[must_use]
    pub fn on(mut self, table: impl Into<String>, row_id: i64) -> Self {
        self.content.table_name = Some(table.into());
        self.content.row_id = Some(row_id);
        self
    }

    /// The record's title as it is now (kept when the record is gone).
    #[must_use]
    pub fn titled(mut self, title: impl Into<String>) -> Self {
        self.content.row_title = Some(title.into());
        self
    }

    /// The details: `{"changes": [...]}`, `{"values": {...}}`, a reason, ….
    #[must_use]
    pub fn data(mut self, data: Value) -> Self {
        self.content.data = data;
        self
    }

    /// The scope rows the record belongs to: `[["legal_entities", 3]]`.
    #[must_use]
    pub fn scopes(mut self, scopes: Value) -> Self {
        self.content.scopes = scopes;
        self
    }

    /// By a user of the database the entry goes into.
    #[must_use]
    pub fn by(mut self, user_id: i64) -> Self {
        self.actor = Actor::User(user_id);
        self
    }

    /// By someone named here (an account on the portal, a person whose
    /// sign-in failed).
    #[must_use]
    pub fn by_person(
        mut self,
        id: Option<i64>,
        name: Option<String>,
        email: Option<String>,
    ) -> Self {
        self.actor = Actor::Given { id, name, email };
        self
    }

    /// `via` other than the context's (a framework job naming itself).
    #[must_use]
    pub fn via(mut self, via: impl Into<String>) -> Self {
        self.content.via = via.into();
        self
    }
}

/// Records `entry` in `db`'s chain, in a transaction of its own. Does
/// nothing in an app without the audit log.
///
/// # Errors
///
/// The database error.
pub async fn record(db: &Db, entry: Entry) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    let mut tx = fse_orm::begin_immediate(db).await?;
    record_in(&mut tx, entry).await?;
    tx.commit().await?;
    Ok(())
}

/// Records `entry` inside the caller's transaction (begun with
/// `fse_orm::begin_immediate`), so the change and its entry are one write.
/// Does nothing in an app without the audit log.
///
/// # Errors
///
/// The database error.
pub async fn record_in(conn: &mut DbConn, entry: Entry) -> AppResult<()> {
    let Some(how) = current() else {
        return Ok(());
    };
    let mut content = entry.content;
    if content.via.is_empty() {
        content.via = how.via;
    }
    content.request_id = content.request_id.or(how.request_id);
    content.ip = content.ip.or(how.ip);
    content.user_agent = content.user_agent.or(how.user_agent);
    match entry.actor {
        Actor::Nobody => {}
        Actor::User(id) => {
            content.actor_id = Some(id);
            let (name, email) = person(conn, id).await;
            content.actor_name = name;
            content.actor_email = email;
        }
        Actor::Given { id, name, email } => {
            content.actor_id = id;
            content.actor_name = name;
            content.actor_email = email;
        }
    }
    chain::append(conn, entry.kind, &content).await?;
    Ok(())
}

/// A user's name and e-mail as they are now — `None`s when there is no
/// such user (or no `users` table).
async fn person(conn: &mut DbConn, id: i64) -> (Option<String>, Option<String>) {
    let Ok(Some(row)) = sqlx::query("SELECT * FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
    else {
        return (None, None);
    };
    let email: Option<String> = row.try_get("email").ok();
    let first: Option<String> = row.try_get("first_name").ok().flatten();
    let last: Option<String> = row.try_get("last_name").ok().flatten();
    let name = [first, last]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    ((!name.is_empty()).then_some(name), email)
}

/// The settings of a chain's database: `fse_settings` keys.
pub(crate) mod settings_keys {
    pub const HISTORY_FOR_READERS: &str = "audit.history_for_readers";
    pub const DIGEST: &str = "audit.digest";
    pub const DIGEST_SENT: &str = "audit.digest_sent_seq";

    pub fn retention(category: &str) -> String {
        format!("audit.retention.{category}")
    }
    pub fn retention_previous(category: &str) -> String {
        format!("audit.retention.{category}.previous")
    }
    pub fn retention_from(category: &str) -> String {
        format!("audit.retention.{category}.from")
    }
}

/// The categories retention applies to.
pub const RETENTION_CATEGORIES: [Kind; 2] = [Kind::Change, Kind::Access];

/// The retention settings of one category.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Retention {
    /// What was asked for; `None` = forever.
    pub requested: Option<i64>,
    /// What applies until `from` (a pending shortening).
    pub previous: Option<i64>,
    /// When `requested` applies.
    pub from: Option<String>,
}

impl Retention {
    /// The retention in force now.
    #[must_use]
    pub fn in_force(&self) -> Option<i64> {
        match &self.from {
            Some(from) if chain::parse_at(from).is_some_and(|f| f > chrono::Utc::now()) => {
                self.previous
            }
            _ => self.requested,
        }
    }
}

async fn setting(db: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    // A database without the settings table has no settings.
    Ok(crate::settings::get(db, key).await.ok().flatten())
}

/// The retention of `category` in `db`.
///
/// # Errors
///
/// The database error.
pub async fn retention(db: &SqlitePool, category: Kind) -> Result<Retention, sqlx::Error> {
    let c = category.as_str();
    let days = |v: Option<String>| v.and_then(|v| v.parse::<i64>().ok());
    Ok(Retention {
        requested: days(setting(db, &settings_keys::retention(c)).await?),
        previous: days(setting(db, &settings_keys::retention_previous(c)).await?),
        from: setting(db, &settings_keys::retention_from(c)).await?,
    })
}

/// Whether the readers of a record see its history (default yes).
///
/// # Errors
///
/// The database error.
pub async fn history_for_readers(db: &SqlitePool) -> Result<bool, sqlx::Error> {
    Ok(setting(db, settings_keys::HISTORY_FOR_READERS)
        .await?
        .is_none_or(|v| v != "false"))
}

/// Whether the daily digest mail goes to the admins of `db`.
///
/// # Errors
///
/// The database error.
pub async fn digest_enabled(db: &SqlitePool) -> Result<bool, sqlx::Error> {
    Ok(setting(db, settings_keys::DIGEST)
        .await?
        .is_some_and(|v| v == "true"))
}

/// Why a retention can't be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionError {
    BelowMinimum,
}

/// Sets the retention of `category` (`None` = forever) and records the
/// change. Below [`MIN_RETENTION_DAYS`] is refused; a shortening applies
/// [`RETENTION_DELAY_DAYS`] later, a lengthening at once.
///
/// # Errors
///
/// The database error; `Ok(Err(..))` for a refused value.
pub async fn set_retention(
    db: &SqlitePool,
    category: Kind,
    days: Option<i64>,
    by: i64,
) -> AppResult<Result<(), RetentionError>> {
    if days.is_some_and(|d| d < MIN_RETENTION_DAYS) {
        return Ok(Err(RetentionError::BelowMinimum));
    }
    let current = retention(db, category).await?;
    if current.requested == days {
        return Ok(Ok(()));
    }
    let shorter = match (days, current.requested) {
        (Some(new), Some(old)) => new < old,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let now = chrono::Utc::now();
    let (previous, from) = if shorter {
        (
            current.in_force(),
            Some(
                (now + chrono::Duration::days(RETENTION_DELAY_DAYS))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            ),
        )
    } else {
        (None, None)
    };
    let c = category.as_str();
    let mut tx = fse_orm::begin_immediate(db).await?;
    let entries = [
        (settings_keys::retention(c), days.map(|d| d.to_string())),
        (
            settings_keys::retention_previous(c),
            previous.map(|d| d.to_string()),
        ),
        (settings_keys::retention_from(c), from.clone()),
    ];
    for (key, value) in entries {
        match value {
            Some(value) => {
                sqlx::query(
                    "INSERT INTO fse_settings (key, value) VALUES (?, ?) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .bind(&key)
                .bind(value)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM fse_settings WHERE key = ?")
                    .bind(&key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    record_in(
        &mut tx,
        Entry::system("retention_changed").by(by).data(json!({
            "category": c,
            "days": days,
            "previous": current.requested,
            "applies_from": from,
        })),
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// Sets a yes/no audit setting and records it.
///
/// # Errors
///
/// The database error.
#[allow(dead_code)] // the settings page uses it
pub(crate) async fn set_flag(db: &SqlitePool, key: &str, on: bool, by: i64) -> AppResult<()> {
    let mut tx = fse_orm::begin_immediate(db).await?;
    sqlx::query(
        "INSERT INTO fse_settings (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(if on { "true" } else { "false" })
    .execute(&mut *tx)
    .await?;
    record_in(
        &mut tx,
        Entry::system("setting_changed")
            .by(by)
            .data(json!({ "setting": key, "value": on })),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Empties the entries whose retention ran out. Returns how many.
///
/// # Errors
///
/// The database error.
pub(crate) async fn prune_expired(db: &SqlitePool, via: &str) -> AppResult<i64> {
    let mut total = 0;
    for category in RETENTION_CATEGORIES {
        let Some(days) = retention(db, category).await?.in_force() else {
            continue;
        };
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(days))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        total += chain::prune(db, category, days, &cutoff, via).await?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests;
