//! Checks a chain end to end and says where it breaks.
//!
//! - `seq` runs 1, 2, 3, … without gaps, and each entry names the previous
//!   one's hash;
//! - each entry's hash matches its skeleton, and each entry's content its
//!   `content_hash`;
//! - an entry without content was emptied by a `prune` record that
//!   respected the retention in force then — at least [`MIN_RETENTION_DAYS`],
//!   a shortening only [`RETENTION_DELAY_DAYS`] after it was made — and is
//!   older than that record's cutoff;
//! - every checkpoint signs the entry right before it, for this chain, with
//!   a known key.
//!
//! What it can't see on its own: entries removed from the *end* (the chain
//! is then just shorter). The checkpoints anchored outside — the digest
//! mail — are what show that.

use std::collections::HashMap;

use chrono::Duration;
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

use super::chain::{self, COLUMNS, GENESIS_PREV, Kind, Stored};
use super::sign;
use super::{MIN_RETENTION_DAYS, RETENTION_DELAY_DAYS};

/// One problem, at the entry where it shows.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Problem {
    pub seq: i64,
    /// `gap`, `link`, `hash`, `content`, `emptied`, `prune`, `checkpoint`,
    /// `key`, `genesis`.
    pub code: &'static str,
    pub detail: String,
}

/// What [`verify`] found.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Report {
    pub ok: bool,
    pub entries: i64,
    pub head_seq: i64,
    pub head_hash: String,
    pub checkpoints: i64,
    pub last_checkpoint_seq: Option<i64>,
    pub last_checkpoint_at: Option<String>,
    pub emptied: i64,
    pub problems: Vec<Problem>,
}

/// How many problems a report lists; a broken chain is broken from the
/// first one on.
const MAX_PROBLEMS: usize = 100;

struct PruneRecord {
    at: String,
    category: String,
    retention_days: i64,
    cutoff: String,
    count: i64,
}

struct RetentionChange {
    at: chrono::DateTime<chrono::Utc>,
    category: String,
    days: Option<i64>,
}

/// Checks the chain in `db`; `keys` are the public keys (base64) whose
/// checkpoint signatures count.
///
/// # Errors
///
/// The database error (a chain that doesn't verify is an `Ok` report with
/// problems).
pub async fn verify(db: &SqlitePool, keys: &[String]) -> Result<Report, sqlx::Error> {
    let mut walk = Walk::new(keys);
    let mut after = 0i64;
    loop {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM fse_audit_log WHERE seq > ? ORDER BY seq LIMIT 5000"
        ))
        .bind(after)
        .fetch_all(db)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let stored = chain::read(row)?;
            after = stored.seq;
            walk.entry(&stored);
        }
    }
    Ok(walk.finish())
}

/// Checks entries given in order (from the database, or from an export).
pub(crate) struct Walk<'a> {
    keys: &'a [String],
    expected: i64,
    prev: String,
    genesis: Option<String>,
    report: Report,
    prunes: HashMap<i64, PruneRecord>,
    emptied: Vec<(i64, String, String, i64)>,
    retention: Vec<RetentionChange>,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(keys: &'a [String]) -> Self {
        Self {
            keys,
            expected: 1,
            prev: GENESIS_PREV.to_string(),
            genesis: None,
            report: Report::default(),
            prunes: HashMap::new(),
            emptied: Vec::new(),
            retention: Vec::new(),
        }
    }

    fn problem(&mut self, seq: i64, code: &'static str, detail: impl Into<String>) {
        if self.report.problems.len() < MAX_PROBLEMS {
            self.report.problems.push(Problem {
                seq,
                code,
                detail: detail.into(),
            });
        }
    }

    pub(crate) fn entry(&mut self, e: &Stored) {
        self.report.entries += 1;
        if e.seq != self.expected {
            let detail = if e.seq > self.expected {
                format!("entries {}–{} are missing", self.expected, e.seq - 1)
            } else {
                format!("entry {} comes again", e.seq)
            };
            self.problem(e.seq, "gap", detail);
        }
        if e.prev_hash != self.prev {
            self.problem(e.seq, "link", "does not follow the entry before it");
        }
        let hash = chain::chain_hash(e.seq, &e.at, &e.kind, &e.content_hash, &e.prev_hash);
        if hash != e.hash {
            self.problem(e.seq, "hash", "its hash doesn't match the entry");
        }
        match (&e.content, e.pruned_by) {
            (Some(content), _) => {
                if content.hash() != e.content_hash {
                    self.problem(e.seq, "content", "its content was changed");
                }
                self.content(e, content);
            }
            (None, Some(by)) => {
                self.report.emptied += 1;
                self.emptied.push((e.seq, e.kind.clone(), e.at.clone(), by));
            }
            (None, None) => self.problem(e.seq, "emptied", "its content is gone, without pruning"),
        }
        if e.seq == 1 {
            let genesis = e.kind == Kind::Chain.as_str()
                && e.content.as_ref().is_some_and(|c| c.action == "genesis");
            if !genesis {
                self.problem(
                    e.seq,
                    "genesis",
                    "the chain doesn't start with its genesis entry",
                );
            }
            self.genesis = Some(e.hash.clone());
        }
        self.expected = e.seq + 1;
        self.prev.clone_from(&e.hash);
        self.report.head_seq = e.seq;
        self.report.head_hash.clone_from(&e.hash);
    }

    fn content(&mut self, e: &Stored, content: &chain::Content) {
        let data = &content.data;
        match (e.kind.as_str(), content.action.as_str()) {
            ("chain", "checkpoint") => self.checkpoint(e, data),
            ("chain", "prune") => {
                let record = PruneRecord {
                    at: e.at.clone(),
                    category: str_of(data, "category"),
                    retention_days: data["retention_days"].as_i64().unwrap_or(0),
                    cutoff: str_of(data, "cutoff"),
                    count: data["count"].as_i64().unwrap_or(-1),
                };
                self.prunes.insert(e.seq, record);
            }
            ("system", "retention_changed") => {
                if let Some(at) = chain::parse_at(&e.at) {
                    self.retention.push(RetentionChange {
                        at,
                        category: str_of(data, "category"),
                        days: data["days"].as_i64(),
                    });
                }
            }
            _ => {}
        }
    }

    fn checkpoint(&mut self, e: &Stored, data: &Value) {
        self.report.checkpoints += 1;
        self.report.last_checkpoint_seq = Some(e.seq);
        self.report.last_checkpoint_at = Some(e.at.clone());
        let head_seq = data["head_seq"].as_i64().unwrap_or(-1);
        let head_hash = str_of(data, "head_hash");
        if head_seq != e.seq - 1 || head_hash != self.prev {
            self.problem(e.seq, "checkpoint", "doesn't sign the entry before it");
        }
        let chain_id = str_of(data, "chain");
        if self.genesis.as_deref() != Some(chain_id.as_str()) {
            self.problem(e.seq, "checkpoint", "was signed for another chain");
        }
        let public = str_of(data, "public_key");
        if !self.keys.contains(&public) {
            self.problem(e.seq, "key", "signed with a key that isn't known");
            return;
        }
        let message =
            sign::checkpoint_message(&chain_id, head_seq, &head_hash, &str_of(data, "signed_at"));
        if !sign::verify(&public, &message, &str_of(data, "signature")) {
            self.problem(e.seq, "checkpoint", "its signature is wrong");
        }
    }

    /// The retention in force for `category` at `at`: each change takes
    /// effect when made — a shortening only after the delay.
    fn retention_at(&self, category: &str, at: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        let mut requested: Option<i64> = None;
        let mut effective: Vec<(chrono::DateTime<chrono::Utc>, Option<i64>)> = Vec::new();
        for change in self.retention.iter().filter(|c| c.category == category) {
            let shorter = match (change.days, requested) {
                (Some(new), Some(old)) => new < old,
                (Some(_), None) => true,
                (None, _) => false,
            };
            let from = if shorter {
                change.at + Duration::days(RETENTION_DELAY_DAYS)
            } else {
                change.at
            };
            effective.push((from, change.days));
            requested = change.days;
        }
        effective
            .iter()
            .filter(|(from, _)| *from <= at)
            .max_by_key(|(from, _)| *from)
            .and_then(|(_, days)| *days)
    }

    pub(crate) fn finish(mut self) -> Report {
        let mut counts: HashMap<i64, i64> = HashMap::new();
        let emptied = std::mem::take(&mut self.emptied);
        for (seq, kind, at, by) in &emptied {
            *counts.entry(*by).or_default() += 1;
            let Some(record) = self.prunes.get(by) else {
                self.problem(*seq, "emptied", "emptied without a pruning record");
                continue;
            };
            if record.category != *kind || at.as_str() >= record.cutoff.as_str() {
                self.problem(*seq, "emptied", "emptied by a pruning that didn't cover it");
            }
        }
        let prunes: Vec<(i64, String, String, i64, String, i64)> = self
            .prunes
            .iter()
            .map(|(seq, r)| {
                (
                    *seq,
                    r.at.clone(),
                    r.category.clone(),
                    r.retention_days,
                    r.cutoff.clone(),
                    r.count,
                )
            })
            .collect();
        for (seq, at, category, days, cutoff, count) in prunes {
            if counts.get(&seq).copied().unwrap_or(0) != count {
                self.problem(
                    seq,
                    "prune",
                    "emptied a different number of entries than it says",
                );
            }
            if days < MIN_RETENTION_DAYS {
                self.problem(
                    seq,
                    "prune",
                    format!("retention {days} days is below the minimum"),
                );
            }
            let Some(at) = chain::parse_at(&at) else {
                self.problem(seq, "prune", "has no readable time");
                continue;
            };
            if self.retention_at(&category, at) != Some(days) {
                self.problem(seq, "prune", "used a retention that wasn't in force");
            }
            let latest = at - Duration::days(days);
            if chain::parse_at(&cutoff).is_none_or(|c| c > latest) {
                self.problem(seq, "prune", "emptied entries younger than the retention");
            }
        }
        self.report.problems.sort_by_key(|p| p.seq);
        self.report.ok = self.report.problems.is_empty();
        self.report
    }
}

fn str_of(data: &Value, key: &str) -> String {
    data[key].as_str().unwrap_or_default().to_string()
}
