//! `./app audit-keygen`, `./app audit-verify`, `./app audit-checkpoint`.

use std::error::Error;

use sqlx::SqlitePool;

use super::chain::{self, Content, Stored};
use super::verify::{Report, Walk};
use super::{Audit, SigningKey};
use crate::modules::CommandCtx;

type Result = std::result::Result<(), Box<dyn Error>>;

/// Prints a new signing key.
pub(crate) fn keygen(_ctx: CommandCtx) -> std::pin::Pin<Box<dyn Future<Output = Result>>> {
    Box::pin(async {
        let (key, seed) = SigningKey::generate();
        println!("AUDIT_SIGNING_KEY={seed}");
        println!();
        println!(
            "public key: {} (fingerprint {})",
            key.public_key(),
            key.fingerprint()
        );
        println!(
            "Keep the key out of the database and its backups. When you replace it, add the old \
             public key to AUDIT_PREVIOUS_PUBLIC_KEYS so older checkpoints still verify."
        );
        Ok(())
    })
}

/// Checks chains: the ones named (tenant slugs, `platform`, `app`), every
/// one, or an export file (`--file path`).
pub(crate) fn verify(ctx: CommandCtx) -> std::pin::Pin<Box<dyn Future<Output = Result>>> {
    Box::pin(async move {
        let audit = audit_of(&ctx)?;
        if let Some(path) = file_arg(&ctx.args) {
            let report = verify_file(&path, &audit.known_keys)?;
            print_report(&path, &report);
            return if report.ok {
                Ok(())
            } else {
                Err("the export does not verify".into())
            };
        }
        let mut broken = Vec::new();
        for (label, db) in chains(&ctx).await? {
            if !chain::has_schema(&db).await? {
                continue;
            }
            let report = audit.verify(&db).await?;
            print_report(&label, &report);
            if !report.ok {
                broken.push(label);
            }
        }
        if broken.is_empty() {
            Ok(())
        } else {
            Err(format!("broken: {}", broken.join(", ")).into())
        }
    })
}

/// Signs the heads of the chains named (or of every chain) now.
pub(crate) fn checkpoint(ctx: CommandCtx) -> std::pin::Pin<Box<dyn Future<Output = Result>>> {
    Box::pin(async move {
        let audit = audit_of(&ctx)?;
        for (label, db) in chains(&ctx).await? {
            match audit.checkpoint(&db, "command:audit-checkpoint").await? {
                Some(seq) => println!("{label}: checkpoint {seq}"),
                None => println!("{label}: nothing new"),
            }
        }
        Ok(())
    })
}

fn audit_of(ctx: &CommandCtx) -> std::result::Result<std::sync::Arc<Audit>, Box<dyn Error>> {
    ctx.audit
        .clone()
        .ok_or_else(|| "this app has no audit log (FrameworkApp::audit_log)".into())
}

fn file_arg(args: &[String]) -> Option<String> {
    args.iter()
        .position(|a| a == "--file")
        .and_then(|i| args.get(i + 1).cloned())
}

/// The chains named in the arguments, or every chain.
async fn chains(
    ctx: &CommandCtx,
) -> std::result::Result<Vec<(String, SqlitePool)>, Box<dyn Error>> {
    let mut all = Vec::new();
    match &ctx.tenancy {
        Some(registry) => {
            all.push(("platform".to_string(), registry.platform.clone()));
            for tenant in registry.all().await? {
                all.push((tenant.slug.clone(), tenant.db().clone()));
            }
        }
        None => all.push(("app".to_string(), ctx.db().clone())),
    }
    if ctx.args.is_empty() {
        return Ok(all);
    }
    let wanted: Vec<&String> = ctx.args.iter().collect();
    let unknown: Vec<&String> = wanted
        .iter()
        .filter(|w| !all.iter().any(|(label, _)| label == **w))
        .copied()
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "no such chain: {}",
            unknown
                .iter()
                .map(|u| u.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into());
    }
    Ok(all
        .into_iter()
        .filter(|(label, _)| wanted.contains(&label))
        .collect())
}

fn print_report(label: &str, report: &Report) {
    if report.ok {
        println!(
            "{label}: ok — {} entries, head {} ({}), {} checkpoints, {} emptied by retention",
            report.entries, report.head_seq, report.head_hash, report.checkpoints, report.emptied
        );
    } else {
        println!("{label}: BROKEN — {} problem(s)", report.problems.len());
        for p in &report.problems {
            println!("  entry {}: {} ({})", p.seq, p.detail, p.code);
        }
    }
}

/// Checks an export (one JSON object per line, as `/admin/audit/export`
/// writes it) without the database.
///
/// # Errors
///
/// When the file can't be read or a line isn't an entry.
pub(crate) fn verify_file(
    path: &str,
    keys: &[String],
) -> std::result::Result<Report, Box<dyn Error>> {
    let text = std::fs::read_to_string(path)?;
    let mut walk = Walk::new(keys);
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1))?;
        if value.get("seq").is_none() {
            // The header line (keys, chain, when).
            continue;
        }
        walk.entry(&stored_of(&value).ok_or_else(|| format!("line {}: not an entry", n + 1))?);
    }
    Ok(walk.finish())
}

/// An exported entry back as [`Stored`].
pub(crate) fn stored_of(v: &serde_json::Value) -> Option<Stored> {
    let s = |k: &str| v[k].as_str().map(str::to_string);
    let content = v["action"].as_str().map(|action| Content {
        action: action.to_string(),
        actor_id: v["actor_id"].as_i64(),
        actor_name: s("actor_name"),
        actor_email: s("actor_email"),
        via: s("via").unwrap_or_default(),
        request_id: s("request_id"),
        ip: s("ip"),
        user_agent: s("user_agent"),
        table_name: s("table_name"),
        row_id: v["row_id"].as_i64(),
        row_title: s("row_title"),
        scopes: v["scopes"].clone(),
        data: v["data"].clone(),
    });
    Some(Stored {
        seq: v["seq"].as_i64()?,
        at: s("at")?,
        kind: s("kind")?,
        content,
        content_hash: s("content_hash")?,
        prev_hash: s("prev_hash")?,
        hash: s("hash")?,
        pruned_by: v["pruned_by"].as_i64(),
    })
}

/// A stored entry as an export line.
#[allow(dead_code)] // the export route uses it
pub(crate) fn export_line(e: &Stored) -> serde_json::Value {
    let mut out = serde_json::json!({
        "seq": e.seq,
        "at": e.at,
        "kind": e.kind,
        "content_hash": e.content_hash,
        "prev_hash": e.prev_hash,
        "hash": e.hash,
        "pruned_by": e.pruned_by,
    });
    if let Some(c) = &e.content {
        let map = out.as_object_mut().expect("an object");
        for (k, v) in [
            ("action", serde_json::json!(c.action)),
            ("actor_id", serde_json::json!(c.actor_id)),
            ("actor_name", serde_json::json!(c.actor_name)),
            ("actor_email", serde_json::json!(c.actor_email)),
            ("via", serde_json::json!(c.via)),
            ("request_id", serde_json::json!(c.request_id)),
            ("ip", serde_json::json!(c.ip)),
            ("user_agent", serde_json::json!(c.user_agent)),
            ("table_name", serde_json::json!(c.table_name)),
            ("row_id", serde_json::json!(c.row_id)),
            ("row_title", serde_json::json!(c.row_title)),
            ("scopes", c.scopes.clone()),
            ("data", c.data.clone()),
        ] {
            map.insert(k.to_string(), v);
        }
    }
    out
}
