//! The chain's guarantees: what verifies, and every kind of tampering that
//! must not.

use chrono::{Duration, SecondsFormat, Utc};
use serde_json::json;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use super::chain::{self, Content, Kind};
use super::{Audit, AuditLog, Entry, SigningKey, record, scope, system};

async fn db() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with("sqlite::memory:".parse::<SqliteConnectOptions>().unwrap())
        .await
        .unwrap();
    super::ensure_schema(&pool).await.unwrap();
    pool
}

fn new_audit() -> Audit {
    let (_, seed) = SigningKey::generate();
    Audit::resolve(AuditLog::default().signing_key(seed), false).unwrap()
}

async fn add(db: &SqlitePool, n: i64) {
    scope(system("test"), async {
        for i in 0..n {
            record(
                db,
                Entry::change("update")
                    .on("items", i)
                    .titled(format!("Item {i}"))
                    .data(
                        json!({"changes": [{"field": "name", "old": "a", "new": format!("b{i}")}]}),
                    ),
            )
            .await
            .unwrap();
        }
    })
    .await;
}

async fn unlock(db: &SqlitePool) {
    for trigger in ["fse_audit_log_no_delete", "fse_audit_log_only_prune"] {
        sqlx::query(&format!("DROP TRIGGER {trigger}"))
            .execute(db)
            .await
            .unwrap();
    }
}

async fn codes(audit: &Audit, db: &SqlitePool) -> Vec<(i64, &'static str)> {
    let report = audit.verify(db).await.unwrap();
    assert_eq!(report.ok, report.problems.is_empty());
    report.problems.iter().map(|p| (p.seq, p.code)).collect()
}

#[tokio::test]
async fn an_untouched_chain_verifies() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 5).await;
    assert_eq!(audit.checkpoint(&db, "test").await.unwrap(), Some(7));
    // Nothing new: no second checkpoint.
    assert_eq!(audit.checkpoint(&db, "test").await.unwrap(), None);
    let report = audit.verify(&db).await.unwrap();
    assert!(report.ok, "{:?}", report.problems);
    assert_eq!((report.entries, report.checkpoints), (7, 1));
}

#[tokio::test]
async fn nothing_is_recorded_outside_an_app_with_the_log() {
    let db = db().await;
    record(&db, Entry::change("update")).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fse_audit_log")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn the_triggers_refuse_edits_and_deletes() {
    let db = db().await;
    add(&db, 2).await;
    for sql in [
        "UPDATE fse_audit_log SET data = '{}' WHERE seq = 2",
        "UPDATE fse_audit_log SET hash = 'x' WHERE seq = 2",
        "DELETE FROM fse_audit_log WHERE seq = 3",
        // Emptying without saying which pruning did it.
        "UPDATE fse_audit_log SET action = NULL, data = NULL WHERE seq = 2",
    ] {
        let err = sqlx::query(sql).execute(&db).await.unwrap_err();
        assert!(err.to_string().contains("append-only"), "{sql}: {err}");
    }
}

#[tokio::test]
async fn changed_content_is_found() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 3).await;
    unlock(&db).await;
    sqlx::query(
        r#"UPDATE fse_audit_log SET data = '{"changes":[{"field":"name","new":"x","old":"a"}]}' WHERE seq = 3"#,
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE fse_audit_log SET actor_name = 'Somebody Else' WHERE seq = 2")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(codes(&audit, &db).await, [(2, "content"), (3, "content")]);
}

#[tokio::test]
async fn a_removed_entry_is_found() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 4).await;
    unlock(&db).await;
    sqlx::query("DELETE FROM fse_audit_log WHERE seq = 3")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(codes(&audit, &db).await, [(4, "gap"), (4, "link")]);
}

#[tokio::test]
async fn a_rewritten_history_contradicts_its_checkpoint() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 3).await;
    audit.checkpoint(&db, "test").await.unwrap();
    unlock(&db).await;
    // Replace entry 2 with a forged one and recompute every hash after it,
    // the way someone with the database but not the key would.
    let mut forged = Content {
        action: "update".into(),
        via: "web".into(),
        table_name: Some("items".into()),
        row_id: Some(0),
        scopes: json!([]),
        data: json!({"changes": []}),
        ..Content::default()
    };
    forged.row_title = Some("Forged".into());
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT seq, at, kind FROM fse_audit_log WHERE seq >= 2 ORDER BY seq")
            .fetch_all(&db)
            .await
            .unwrap();
    let mut conn = db.acquire().await.unwrap();
    let mut prev: String = sqlx::query_scalar("SELECT hash FROM fse_audit_log WHERE seq = 1")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    for (seq, at, kind) in rows {
        let content_hash = if seq == 2 {
            forged.hash()
        } else {
            sqlx::query_scalar("SELECT content_hash FROM fse_audit_log WHERE seq = ?")
                .bind(seq)
                .fetch_one(&mut *conn)
                .await
                .unwrap()
        };
        let hash = chain::chain_hash(seq, &at, &kind, &content_hash, &prev);
        sqlx::query(
            "UPDATE fse_audit_log SET row_title = CASE WHEN seq = 2 THEN 'Forged' ELSE row_title END, \
             data = CASE WHEN seq = 2 THEN '{\"changes\":[]}' ELSE data END, \
             content_hash = ?, prev_hash = ?, hash = ? WHERE seq = ?",
        )
        .bind(&content_hash)
        .bind(&prev)
        .bind(&hash)
        .bind(seq)
        .execute(&mut *conn)
        .await
        .unwrap();
        prev = hash;
    }
    drop(conn);
    // The links and hashes add up — the signed checkpoint doesn't.
    let found = codes(&audit, &db).await;
    assert!(found.contains(&(5, "checkpoint")), "{found:?}");
    assert!(
        !found.iter().any(|(_, c)| *c == "link" || *c == "hash"),
        "{found:?}"
    );
}

#[tokio::test]
async fn emptying_without_pruning_is_found() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 3).await;
    unlock(&db).await;
    sqlx::query(
        "UPDATE fse_audit_log SET action = NULL, actor_id = NULL, via = NULL, table_name = NULL, \
         row_id = NULL, row_title = NULL, scopes = NULL, data = NULL WHERE seq = 2",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE fse_audit_log SET action = NULL, actor_id = NULL, via = NULL, table_name = NULL, \
         row_id = NULL, row_title = NULL, scopes = NULL, data = NULL, pruned_by = 99 WHERE seq = 3",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(codes(&audit, &db).await, [(2, "emptied"), (3, "emptied")]);
}

/// A chain written at given times: (days ago, kind, content).
async fn chain_at(db: &SqlitePool, entries: &[(i64, Kind, Content)]) {
    let mut conn = db.acquire().await.unwrap();
    let mut prev = chain::GENESIS_PREV.to_string();
    let genesis = Content {
        action: "genesis".into(),
        via: "system".into(),
        scopes: json!([]),
        data: json!({}),
        ..Content::default()
    };
    let at = |days: i64| {
        (Utc::now() - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    prev = chain::insert(&mut conn, 1, &at(1000), Kind::Chain, &genesis, &prev)
        .await
        .unwrap();
    for (i, (days, kind, content)) in entries.iter().enumerate() {
        let seq = i64::try_from(i).unwrap() + 2;
        prev = chain::insert(&mut conn, seq, &at(*days), *kind, content, &prev)
            .await
            .unwrap();
    }
}

fn change(n: i64) -> Content {
    Content {
        action: "update".into(),
        via: "web".into(),
        row_id: Some(n),
        ip: Some("203.0.113.7".into()),
        scopes: json!([]),
        data: json!({}),
        ..Content::default()
    }
}

fn retention_change(days: Option<i64>) -> Content {
    Content {
        action: "retention_changed".into(),
        via: "web".into(),
        scopes: json!([]),
        data: json!({"category": "change", "days": days}),
        ..Content::default()
    }
}

fn cutoff(days: i64) -> String {
    (Utc::now() - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[tokio::test]
async fn pruning_under_the_retention_in_force_verifies() {
    let (db, audit) = (db().await, new_audit());
    // Old changes; 90 days set 40 days ago — applies since 10 days.
    chain_at(
        &db,
        &[
            (300, Kind::Change, change(1)),
            (200, Kind::Change, change(2)),
            (200, Kind::Access, change(3)),
            (40, Kind::System, retention_change(Some(90))),
            (5, Kind::Change, change(4)),
        ],
    )
    .await;
    let pruned = chain::prune(&db, Kind::Change, 90, &cutoff(90), "test")
        .await
        .unwrap();
    assert_eq!(pruned, 2);
    let report = audit.verify(&db).await.unwrap();
    assert!(report.ok, "{:?}", report.problems);
    assert_eq!(report.emptied, 2);
    // Only the content went: who, what, from where.
    let ip: Option<String> = sqlx::query_scalar("SELECT ip FROM fse_audit_log WHERE seq = 2")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(ip, None);
}

#[tokio::test]
async fn pruning_before_a_shortening_applies_is_found() {
    let (db, audit) = (db().await, new_audit());
    // Set 10 days ago: applies only in 20 days.
    chain_at(
        &db,
        &[
            (200, Kind::Change, change(1)),
            (10, Kind::System, retention_change(Some(90))),
        ],
    )
    .await;
    chain::prune(&db, Kind::Change, 90, &cutoff(90), "test")
        .await
        .unwrap();
    assert_eq!(codes(&audit, &db).await, [(4, "prune")]);
}

#[tokio::test]
async fn pruning_below_the_minimum_or_too_young_is_found() {
    let (db, audit) = (db().await, new_audit());
    chain_at(
        &db,
        &[
            (200, Kind::Change, change(1)),
            (100, Kind::System, retention_change(Some(30))),
            (20, Kind::Change, change(2)),
        ],
    )
    .await;
    chain::prune(&db, Kind::Change, 30, &cutoff(10), "test")
        .await
        .unwrap();
    let found = codes(&audit, &db).await;
    // Below the floor, and younger than even the claimed 30 days.
    assert_eq!(
        found
            .iter()
            .filter(|(seq, c)| *seq == 5 && *c == "prune")
            .count(),
        2,
        "{found:?}"
    );
}

#[tokio::test]
async fn checkpoints_with_a_strange_key_or_signature_are_found() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 2).await;
    audit.checkpoint(&db, "test").await.unwrap();
    // Another app's key: its signatures don't count here.
    let stranger = new_audit();
    assert_eq!(codes(&stranger, &db).await, [(4, "key")]);
    // Tampered signature.
    unlock(&db).await;
    sqlx::query("UPDATE fse_audit_log SET data = json_set(data, '$.head_seq', 1) WHERE seq = 4")
        .execute(&db)
        .await
        .unwrap();
    let found = codes(&audit, &db).await;
    assert!(found.contains(&(4, "content")), "{found:?}");
    assert!(found.contains(&(4, "checkpoint")), "{found:?}");
}

#[tokio::test]
async fn concurrent_writers_keep_the_chain_gapless() {
    let path = std::env::temp_dir().join(format!(
        "fse-audit-concurrent-{}-{}.db",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(10)),
        )
        .await
        .unwrap();
    super::ensure_schema(&pool).await.unwrap();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move { add(&pool, 25).await }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let audit = new_audit();
    let report = audit.verify(&pool).await.unwrap();
    assert!(report.ok, "{:?}", report.problems);
    assert_eq!(report.entries, 101);
    pool.close().await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_export_verifies_offline() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 3).await;
    audit.checkpoint(&db, "test").await.unwrap();
    let rows = sqlx::query(&format!(
        "SELECT {} FROM fse_audit_log ORDER BY seq",
        chain::COLUMNS
    ))
    .fetch_all(&db)
    .await
    .unwrap();
    let mut lines = vec![json!({"chain": "test"}).to_string()];
    for row in &rows {
        let stored = chain::read(row).unwrap();
        lines.push(super::commands::export_line(&stored).to_string());
    }
    let path = std::env::temp_dir().join(format!("fse-audit-export-{}.jsonl", std::process::id()));
    std::fs::write(&path, lines.join("\n")).unwrap();
    let report = super::commands::verify_file(path.to_str().unwrap(), &audit.known_keys).unwrap();
    assert!(report.ok, "{:?}", report.problems);
    // One changed character in the file: found.
    std::fs::write(&path, lines.join("\n").replacen("Item 1", "Item 9", 1)).unwrap();
    let report = super::commands::verify_file(path.to_str().unwrap(), &audit.known_keys).unwrap();
    assert!(!report.ok);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn retention_settings_keep_the_floor_and_the_delay() {
    let (db, audit) = (db().await, new_audit());
    add(&db, 2).await;
    scope(system("test"), async {
        assert_eq!(
            super::set_retention(&db, Kind::Change, Some(30), 1)
                .await
                .unwrap(),
            Err(super::RetentionError::BelowMinimum)
        );
        super::set_retention(&db, Kind::Change, Some(120), 1)
            .await
            .unwrap()
            .unwrap();
        // A shortening from "forever": still forever for the delay.
        let r = super::retention(&db, Kind::Change).await.unwrap();
        assert_eq!((r.requested, r.in_force()), (Some(120), None));
        // Lengthening applies at once.
        super::set_retention(&db, Kind::Change, None, 1)
            .await
            .unwrap()
            .unwrap();
        let r = super::retention(&db, Kind::Change).await.unwrap();
        assert_eq!((r.requested, r.in_force(), r.from), (None, None, None));
        // Nothing is old enough, nothing pruned, the chain verifies.
        assert_eq!(super::prune_expired(&db, "test").await.unwrap(), 0);
    })
    .await;
    let report = audit.verify(&db).await.unwrap();
    assert!(report.ok, "{:?}", report.problems);
}
