//! The audit log's own jobs: a signed checkpoint of every chain (hourly by
//! default), and once a day the retention run and the digest mail.

use std::sync::Arc;

use serde_json::json;
use sqlx::SqlitePool;
use tokio_cron_scheduler::{Job, JobScheduler};

use super::{Audit, Entry, chain, digest_enabled, prune_expired, record, settings_keys};
use crate::config::Config;
use crate::error::AppResult;

/// Where the chains are.
#[derive(Clone)]
pub(crate) enum Chains {
    /// The app's own database.
    App(SqlitePool),
    /// The platform's (accounts), and every tenant's.
    Tenancy(SqlitePool),
}

impl Chains {
    /// Every chain as (label, database).
    pub(crate) async fn all(&self) -> AppResult<Vec<(String, SqlitePool)>> {
        Ok(match self {
            Chains::App(db) => vec![("app".to_string(), db.clone())],
            Chains::Tenancy(platform) => {
                let mut all = vec![("platform".to_string(), platform.clone())];
                for tenant in crate::tenancy::tenants().await? {
                    all.push((tenant.slug.clone(), tenant.db().clone()));
                }
                all
            }
        })
    }
}

/// Signs every chain's head.
pub(crate) async fn checkpoint_all(audit: &Audit, chains: &Chains) -> AppResult<()> {
    for (label, db) in chains.all().await? {
        if let Err(err) = audit.checkpoint(&db, "cron:audit-checkpoint").await {
            tracing::error!(chain = %label, error = %err, "audit checkpoint failed");
        }
    }
    Ok(())
}

/// The daily run: retention, then the digest.
pub(crate) async fn daily(
    audit: &Audit,
    chains: &Chains,
    cfg: &Config,
    admin_roles: Option<fn() -> Vec<&'static str>>,
) -> AppResult<()> {
    let mut lines = Vec::new();
    for (label, db) in chains.all().await? {
        let pruned = super::scope(super::system("cron:audit-daily"), async {
            prune_expired(&db, "cron:audit-daily").await
        })
        .await;
        if let Err(err) = pruned {
            tracing::error!(chain = %label, error = %err, "audit retention run failed");
        }
        audit.checkpoint(&db, "cron:audit-daily").await?;
        let Some(line) = head_line(&label, &db).await? else {
            continue;
        };
        if digest_enabled(&db).await? {
            send_digest(audit, cfg, &label, &db, &line, admin_roles).await;
        }
        lines.push(line);
    }
    if let Some(to) = &audit.digest_to
        && !lines.is_empty()
    {
        let body = digest_body(audit, &lines);
        if let Err(err) = crate::mail::send_mail(cfg, to, "Audit log digest", &body).await {
            tracing::error!(error = %err, "the operator's audit digest couldn't be sent");
        }
    }
    Ok(())
}

/// `label: seq N, hash H` of the chain's newest checkpoint.
async fn head_line(label: &str, db: &SqlitePool) -> AppResult<Option<String>> {
    if !chain::has_schema(db).await? {
        return Ok(None);
    }
    let head: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT seq, hash, data FROM fse_audit_log \
         WHERE kind = 'chain' AND action = 'checkpoint' ORDER BY seq DESC LIMIT 1",
    )
    .fetch_optional(db)
    .await?;
    Ok(head.map(|(seq, hash, data)| {
        let data: serde_json::Value = serde_json::from_str(&data).unwrap_or_default();
        format!(
            "{label}: checkpoint {seq}, hash {hash}, signs entry {} ({})",
            data["head_seq"], data["head_hash"]
        )
    }))
}

fn digest_body(audit: &Audit, lines: &[String]) -> String {
    format!(
        "Prüfwerte des Protokolls / audit log checkpoints — {}\n\n{}\n\n\
         Schlüssel / key: {} (Fingerabdruck / fingerprint {})\n\n\
         Bitte aufbewahren: stimmt das Protokoll später nicht mehr mit diesen Werten \
         überein, wurde es verändert.\n\
         Keep this mail: if the log later doesn't match these values, it was changed.\n",
        chain::now(),
        lines.join("\n"),
        audit.key.public_key(),
        audit.key.fingerprint(),
    )
}

/// The digest of one chain to its admins, once per new checkpoint.
async fn send_digest(
    audit: &Audit,
    cfg: &Config,
    label: &str,
    db: &SqlitePool,
    line: &str,
    admin_roles: Option<fn() -> Vec<&'static str>>,
) {
    let sent = crate::settings::get(db, settings_keys::DIGEST_SENT)
        .await
        .ok()
        .flatten();
    if sent.as_deref() == Some(line) {
        return;
    }
    let roles = admin_roles.map(|f| f()).unwrap_or_default();
    let mut recipients = Vec::new();
    for role in roles {
        let emails: Vec<String> = sqlx::query_scalar("SELECT email FROM users WHERE role = ?")
            .bind(role)
            .fetch_all(db)
            .await
            .unwrap_or_default();
        recipients.extend(emails);
    }
    let body = digest_body(audit, &[line.to_string()]);
    let mut delivered = false;
    for to in &recipients {
        match crate::mail::send_mail(cfg, to, "Prüfwerte des Protokolls", &body).await {
            Ok(()) => delivered = true,
            Err(err) => tracing::error!(chain = %label, error = %err, "audit digest not sent"),
        }
    }
    if delivered {
        let _ = crate::settings::set(db, settings_keys::DIGEST_SENT, line).await;
        let _ = super::scope(super::system("cron:audit-daily"), async {
            record(
                db,
                Entry::system("digest_sent").data(json!({ "recipients": recipients.len() })),
            )
            .await
        })
        .await;
    }
}

/// Adds the checkpoint and daily jobs.
pub(crate) async fn install(
    sched: &JobScheduler,
    audit: Arc<Audit>,
    chains: Chains,
    cfg: Arc<Config>,
    admin_roles: Option<fn() -> Vec<&'static str>>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let (a, c) = (audit.clone(), chains.clone());
    sched
        .add(Job::new_repeated_async(
            audit.checkpoint_every,
            move |_, _| {
                let (audit, chains) = (a.clone(), c.clone());
                Box::pin(async move {
                    if let Err(err) = checkpoint_all(&audit, &chains).await {
                        tracing::error!(error = %err, "audit checkpoints failed");
                    }
                })
            },
        )?)
        .await?;
    sched
        .add(Job::new_async("0 30 3 * * *", move |_, _| {
            let (audit, chains, cfg) = (audit.clone(), chains.clone(), cfg.clone());
            Box::pin(async move {
                if let Err(err) = daily(&audit, &chains, &cfg, admin_roles).await {
                    tracing::error!(error = %err, "the audit log's daily run failed");
                }
            })
        })?)
        .await?;
    Ok(())
}
