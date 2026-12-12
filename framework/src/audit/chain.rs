//! The chain: the `fse_audit_log` table, how an entry is hashed, appended
//! and — for retention — emptied.
//!
//! Every database the framework logs into (a tenant's, the app's, the
//! platform's) holds one chain. An entry is
//!
//! - its **skeleton** — `seq` (gapless), `at`, `kind`, `content_hash`,
//!   `prev_hash`, `hash`, `pruned_by` — which never goes away, and
//! - its **content** — who, how, what, the changes — which retention may
//!   empty later.
//!
//! `content_hash` is the SHA-256 of the content as canonical JSON;
//! `hash` covers `seq`, `at`, `kind`, `content_hash` and the previous
//! entry's `hash`. So changing, removing or inserting an entry breaks the
//! chain from there on, while emptying an entry's content (and only that)
//! leaves it intact — which is what [`super::verify`] relies on.
//!
//! Triggers refuse DELETE, and any UPDATE but the one retention makes
//! (content to NULL, `pruned_by` set, the skeleton untouched): a bug or a
//! stray query can't rewrite the log. Someone with direct database access
//! can drop the triggers; the hashes, signed checkpoints and the digest
//! mail are what catch that.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{Row as _, SqliteConnection, SqlitePool};

/// The `prev_hash` of the first entry.
pub(crate) const GENESIS_PREV: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// What an entry is about. Retention applies per category: `change` and
/// `access` entries may be emptied after their retention, `system` and
/// `chain` entries (settings, retention changes, checkpoints, pruning) never.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A record was created, changed, deleted, acted on or linked.
    Change,
    /// Signing in and out, refused access, invitations, access levels.
    Access,
    /// Settings, commands, provisioning, maintenance, exports.
    System,
    /// The chain's own records: genesis, checkpoints, pruning.
    Chain,
}

impl Kind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Change => "change",
            Kind::Access => "access",
            Kind::System => "system",
            Kind::Chain => "chain",
        }
    }
}

/// The part of an entry retention may empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Content {
    pub action: String,
    pub actor_id: Option<i64>,
    pub actor_name: Option<String>,
    pub actor_email: Option<String>,
    pub via: String,
    pub request_id: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub table_name: Option<String>,
    pub row_id: Option<i64>,
    pub row_title: Option<String>,
    /// `[["legal_entities", 3], …]` — the scope rows the record belongs to.
    pub scopes: Value,
    /// The changes, the snapshot, the details.
    pub data: Value,
}

impl Content {
    fn as_json(&self) -> Value {
        json!({
            "action": self.action,
            "actor_id": self.actor_id,
            "actor_name": self.actor_name,
            "actor_email": self.actor_email,
            "via": self.via,
            "request_id": self.request_id,
            "ip": self.ip,
            "user_agent": self.user_agent,
            "table_name": self.table_name,
            "row_id": self.row_id,
            "row_title": self.row_title,
            "scopes": self.scopes,
            "data": self.data,
        })
    }

    pub(crate) fn hash(&self) -> String {
        sha256_hex(canonical(&self.as_json()).as_bytes())
    }
}

/// One row of the chain as stored.
#[derive(Debug, Clone)]
pub(crate) struct Stored {
    pub seq: i64,
    pub at: String,
    pub kind: String,
    pub content: Option<Content>,
    pub content_hash: String,
    pub prev_hash: String,
    pub hash: String,
    pub pruned_by: Option<i64>,
}

/// JSON with object keys sorted at every level and no whitespace — the
/// same value always gives the same bytes, whatever order it was built in.
pub(crate) fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The chain hash of an entry.
pub(crate) fn chain_hash(seq: i64, at: &str, kind: &str, content_hash: &str, prev: &str) -> String {
    sha256_hex(format!("fse-audit:v1\n{seq}\n{at}\n{kind}\n{content_hash}\n{prev}").as_bytes())
}

/// Now, as entries store it: UTC, RFC 3339 with milliseconds.
pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn parse_at(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Creates the table, its indexes and the append-only triggers if this
/// database doesn't have them yet.
///
/// # Errors
///
/// The database error.
pub(crate) async fn ensure_schema(db: &SqlitePool) -> Result<(), sqlx::Error> {
    const CONTENT: &[&str] = &[
        "action",
        "actor_id",
        "actor_name",
        "actor_email",
        "via",
        "request_id",
        "ip",
        "user_agent",
        "table_name",
        "row_id",
        "row_title",
        "scopes",
        "data",
    ];
    let emptied = CONTENT
        .iter()
        .map(|c| format!("NEW.{c} IS NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let statements = [
        "CREATE TABLE IF NOT EXISTS fse_audit_log (\
         seq INTEGER PRIMARY KEY NOT NULL, \
         at TEXT NOT NULL, \
         kind TEXT NOT NULL, \
         action TEXT, \
         actor_id INTEGER, \
         actor_name TEXT, \
         actor_email TEXT, \
         via TEXT, \
         request_id TEXT, \
         ip TEXT, \
         user_agent TEXT, \
         table_name TEXT, \
         row_id INTEGER, \
         row_title TEXT, \
         scopes TEXT, \
         data TEXT, \
         content_hash TEXT NOT NULL, \
         prev_hash TEXT NOT NULL, \
         hash TEXT NOT NULL, \
         pruned_by INTEGER)"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS fse_audit_log_row ON fse_audit_log (table_name, row_id, seq)"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS fse_audit_log_actor ON fse_audit_log (actor_id, seq)"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS fse_audit_log_kind ON fse_audit_log (kind, seq)".to_string(),
        "CREATE INDEX IF NOT EXISTS fse_audit_log_request ON fse_audit_log (request_id)"
            .to_string(),
        "CREATE TRIGGER IF NOT EXISTS fse_audit_log_no_delete BEFORE DELETE ON fse_audit_log \
         BEGIN SELECT RAISE(ABORT, 'fse_audit_log is append-only'); END"
            .to_string(),
        format!(
            "CREATE TRIGGER IF NOT EXISTS fse_audit_log_only_prune BEFORE UPDATE ON fse_audit_log \
             WHEN NOT (OLD.pruned_by IS NULL AND NEW.pruned_by IS NOT NULL \
             AND NEW.seq = OLD.seq AND NEW.at = OLD.at AND NEW.kind = OLD.kind \
             AND NEW.content_hash = OLD.content_hash AND NEW.prev_hash = OLD.prev_hash \
             AND NEW.hash = OLD.hash AND {emptied}) \
             BEGIN SELECT RAISE(ABORT, 'fse_audit_log is append-only'); END"
        ),
    ];
    for sql in statements {
        sqlx::query(&sql).execute(db).await?;
    }
    Ok(())
}

/// Whether this database has a chain at all.
pub(crate) async fn has_schema(db: &SqlitePool) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'fse_audit_log'",
    )
    .fetch_optional(db)
    .await?;
    Ok(found.is_some())
}

/// The newest entry's `seq` and `hash`.
pub(crate) async fn head(
    conn: &mut SqliteConnection,
) -> Result<Option<(i64, String)>, sqlx::Error> {
    sqlx::query_as("SELECT seq, hash FROM fse_audit_log ORDER BY seq DESC LIMIT 1")
        .fetch_optional(conn)
        .await
}

/// Appends one entry after the current head (starting the chain with its
/// genesis entry when it's empty) and returns its `seq` and `hash`. Must run
/// inside a write transaction (`BEGIN IMMEDIATE`), which is what keeps
/// concurrent writers from reading the same head.
///
/// # Errors
///
/// The database error.
pub(crate) async fn append(
    conn: &mut SqliteConnection,
    kind: Kind,
    content: &Content,
) -> Result<(i64, String), sqlx::Error> {
    let (seq, prev) = if let Some((seq, hash)) = head(conn).await? {
        (seq + 1, hash)
    } else {
        let genesis = genesis_content();
        let hash = insert(conn, 1, &now(), Kind::Chain, &genesis, GENESIS_PREV).await?;
        (2, hash)
    };
    let hash = insert(conn, seq, &now(), kind, content, &prev).await?;
    Ok((seq, hash))
}

fn genesis_content() -> Content {
    let mut nonce = [0u8; 16];
    rand::Rng::fill(&mut rand::rng(), &mut nonce);
    Content {
        action: "genesis".into(),
        via: "system".into(),
        scopes: json!([]),
        data: json!({
            "nonce": sha256_hex(&nonce),
            "framework": env!("CARGO_PKG_VERSION"),
        }),
        ..Content::default()
    }
}

/// Writes one entry with the given `seq`, time and predecessor — what
/// [`append`] does after reading the head.
pub(crate) async fn insert(
    conn: &mut SqliteConnection,
    seq: i64,
    at: &str,
    kind: Kind,
    content: &Content,
    prev: &str,
) -> Result<String, sqlx::Error> {
    let content_hash = content.hash();
    let hash = chain_hash(seq, at, kind.as_str(), &content_hash, prev);
    sqlx::query(
        "INSERT INTO fse_audit_log (seq, at, kind, action, actor_id, actor_name, actor_email, \
         via, request_id, ip, user_agent, table_name, row_id, row_title, scopes, data, \
         content_hash, prev_hash, hash) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(seq)
    .bind(at)
    .bind(kind.as_str())
    .bind(&content.action)
    .bind(content.actor_id)
    .bind(&content.actor_name)
    .bind(&content.actor_email)
    .bind(&content.via)
    .bind(&content.request_id)
    .bind(&content.ip)
    .bind(&content.user_agent)
    .bind(&content.table_name)
    .bind(content.row_id)
    .bind(&content.row_title)
    .bind(canonical(&content.scopes))
    .bind(canonical(&content.data))
    .bind(&content_hash)
    .bind(prev)
    .bind(&hash)
    .execute(conn)
    .await?;
    Ok(hash)
}

/// The columns [`read`] selects, in its order.
pub(crate) const COLUMNS: &str = "seq, at, kind, action, actor_id, actor_name, actor_email, via, \
     request_id, ip, user_agent, table_name, row_id, row_title, scopes, data, content_hash, \
     prev_hash, hash, pruned_by";

/// A stored row back as [`Stored`] (`COLUMNS` order).
pub(crate) fn read(row: &sqlx::sqlite::SqliteRow) -> Result<Stored, sqlx::Error> {
    let action: Option<String> = row.try_get("action")?;
    let pruned_by: Option<i64> = row.try_get("pruned_by")?;
    let content = match action {
        Some(action) => Some(Content {
            action,
            actor_id: row.try_get("actor_id")?,
            actor_name: row.try_get("actor_name")?,
            actor_email: row.try_get("actor_email")?,
            via: row.try_get::<Option<String>, _>("via")?.unwrap_or_default(),
            request_id: row.try_get("request_id")?,
            ip: row.try_get("ip")?,
            user_agent: row.try_get("user_agent")?,
            table_name: row.try_get("table_name")?,
            row_id: row.try_get("row_id")?,
            row_title: row.try_get("row_title")?,
            scopes: parse_json(row.try_get("scopes")?),
            data: parse_json(row.try_get("data")?),
        }),
        None => None,
    };
    Ok(Stored {
        seq: row.try_get("seq")?,
        at: row.try_get("at")?,
        kind: row.try_get("kind")?,
        content,
        content_hash: row.try_get("content_hash")?,
        prev_hash: row.try_get("prev_hash")?,
        hash: row.try_get("hash")?,
        pruned_by,
    })
}

fn parse_json(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Empties the content of every `kind` entry older than `cutoff` that
/// isn't empty yet, after appending the `prune` record that names them —
/// one transaction. Returns how many were emptied.
///
/// # Errors
///
/// The database error.
pub(crate) async fn prune(
    db: &SqlitePool,
    kind: Kind,
    retention_days: i64,
    cutoff: &str,
    via: &str,
) -> Result<i64, sqlx::Error> {
    let mut tx = fse_orm::begin_immediate(db).await?;
    let range: (Option<i64>, Option<i64>, i64) = sqlx::query_as(
        "SELECT MIN(seq), MAX(seq), COUNT(*) FROM fse_audit_log \
         WHERE kind = ? AND pruned_by IS NULL AND at < ?",
    )
    .bind(kind.as_str())
    .bind(cutoff)
    .fetch_one(&mut *tx)
    .await?;
    let (Some(from), Some(to), count) = range else {
        return Ok(0);
    };
    let record = Content {
        action: "prune".into(),
        via: via.into(),
        scopes: json!([]),
        data: json!({
            "category": kind.as_str(),
            "retention_days": retention_days,
            "cutoff": cutoff,
            "from_seq": from,
            "to_seq": to,
            "count": count,
        }),
        ..Content::default()
    };
    let (prune_seq, _) = append(&mut tx, Kind::Chain, &record).await?;
    sqlx::query(
        "UPDATE fse_audit_log SET action = NULL, actor_id = NULL, actor_name = NULL, \
         actor_email = NULL, via = NULL, request_id = NULL, ip = NULL, user_agent = NULL, \
         table_name = NULL, row_id = NULL, row_title = NULL, scopes = NULL, data = NULL, \
         pruned_by = ? WHERE kind = ? AND pruned_by IS NULL AND at < ? AND seq < ?",
    )
    .bind(prune_seq)
    .bind(kind.as_str())
    .bind(cutoff)
    .bind(prune_seq)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let a = json!({"b": 1, "a": {"z": [1, {"y": 2, "x": 1}], "c": null}, "s": "ä\"q"});
        let b: Value =
            serde_json::from_str(r#"{"s":"ä\"q","a":{"c":null,"z":[1,{"x":1,"y":2}]},"b":1}"#)
                .unwrap();
        assert_eq!(canonical(&a), canonical(&b));
        assert_eq!(
            canonical(&a),
            r#"{"a":{"c":null,"z":[1,{"x":1,"y":2}]},"b":1,"s":"ä\"q"}"#
        );
    }

    #[test]
    fn the_hash_covers_every_part_of_an_entry() {
        let base = chain_hash(2, "2026-01-01T00:00:00.000Z", "change", "c", "p");
        assert_ne!(
            base,
            chain_hash(3, "2026-01-01T00:00:00.000Z", "change", "c", "p")
        );
        assert_ne!(
            base,
            chain_hash(2, "2026-01-01T00:00:00.001Z", "change", "c", "p")
        );
        assert_ne!(
            base,
            chain_hash(2, "2026-01-01T00:00:00.000Z", "access", "c", "p")
        );
        assert_ne!(
            base,
            chain_hash(2, "2026-01-01T00:00:00.000Z", "change", "d", "p")
        );
        assert_ne!(
            base,
            chain_hash(2, "2026-01-01T00:00:00.000Z", "change", "c", "q")
        );
        let content = Content {
            action: "update".into(),
            data: json!({"changes": [{"field": "name", "old": "a", "new": "b"}]}),
            ..Content::default()
        };
        let mut other = content.clone();
        other.data = json!({"changes": [{"field": "name", "old": "a", "new": "c"}]});
        assert_ne!(content.hash(), other.hash());
    }
}
