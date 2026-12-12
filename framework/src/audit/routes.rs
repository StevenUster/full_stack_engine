//! The Protokoll pages: the log (`/admin/audit`, filters, an entry),
//! checking it, exporting it (`audit_log.read`), its settings (admins) —
//! and the history a record's own page shows.

use actix_web::http::header;
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite};

use super::chain::{self, COLUMNS, Kind, Stored};
use super::{
    Audit, Entry, MIN_RETENTION_DAYS, READ_PERMISSION, RETENTION_DELAY_DAYS, RetentionError,
    history_for_readers, record, retention, settings_keys,
};
use crate::AppData;
use crate::RenderTplExt as _;
use crate::error::{AppError, AppResult};
use crate::models::CurrentUser;
use crate::tenancy::RequestDb as _;

/// Entries per page.
const PER_PAGE: i64 = 50;
/// Entries a record's history shows.
const HISTORY: i64 = 20;

pub(crate) fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/admin/audit", web::get().to(list))
        .route("/admin/audit/verify", web::post().to(verify_page))
        .route("/admin/audit/export", web::get().to(export))
        .route("/admin/audit/settings", web::get().to(settings_page))
        .route("/admin/audit/settings", web::post().to(settings_save))
        .route("/admin/audit/{seq}", web::get().to(entry_page));
}

fn require_reader(user: &CurrentUser) -> AppResult<()> {
    if user.has_permission(READ_PERMISSION) {
        Ok(())
    } else {
        Err(AppError::NoAuth)
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    kind: Option<String>,
    actor: Option<String>,
    table: Option<String>,
    row: Option<String>,
    from: Option<String>,
    to: Option<String>,
    q: Option<String>,
    request: Option<String>,
    page: Option<i64>,
}

fn clean(value: Option<&String>) -> Option<&str> {
    value.map(|v| v.trim()).filter(|v| !v.is_empty())
}

impl ListQuery {
    /// `WHERE …` with its binds, from the filters.
    fn apply(&self, qb: &mut QueryBuilder<'_, Sqlite>) {
        qb.push(" WHERE 1 = 1");
        if let Some(kind) = clean(self.kind.as_ref())
            .filter(|k| ["change", "access", "system", "chain"].contains(k))
        {
            qb.push(" AND kind = ").push_bind(kind.to_string());
        }
        if let Some(actor) = clean(self.actor.as_ref()).and_then(|a| a.parse::<i64>().ok()) {
            qb.push(" AND actor_id = ").push_bind(actor);
        }
        if let Some(table) = clean(self.table.as_ref()) {
            qb.push(" AND table_name = ").push_bind(table.to_string());
        }
        if let Some(row) = clean(self.row.as_ref()).and_then(|r| r.parse::<i64>().ok()) {
            qb.push(" AND row_id = ").push_bind(row);
        }
        if let Some(request) = clean(self.request.as_ref()) {
            qb.push(" AND request_id = ").push_bind(request.to_string());
        }
        if let Some(from) = clean(self.from.as_ref()).filter(|d| is_date(d)) {
            qb.push(" AND at >= ").push_bind(from.to_string());
        }
        if let Some(to) = clean(self.to.as_ref()).filter(|d| is_date(d)) {
            // The whole day: everything that sorts before the next one.
            qb.push(" AND at < ").push_bind(format!("{to}U"));
        }
        if let Some(q) = clean(self.q.as_ref()) {
            let like = format!("%{}%", fse_orm::escape_like(q));
            qb.push(" AND (");
            for (i, column) in [
                "row_title",
                "actor_name",
                "actor_email",
                "action",
                "data",
                "ip",
            ]
            .iter()
            .enumerate()
            {
                if i > 0 {
                    qb.push(" OR ");
                }
                qb.push(format!("{column} LIKE "))
                    .push_bind(like.clone())
                    .push(" ESCAPE '\\'");
            }
            qb.push(")");
        }
    }

    /// The filters as a query string (for the page links).
    fn as_query(&self) -> String {
        [
            ("kind", &self.kind),
            ("actor", &self.actor),
            ("table", &self.table),
            ("row", &self.row),
            ("from", &self.from),
            ("to", &self.to),
            ("q", &self.q),
            ("request", &self.request),
        ]
        .iter()
        .filter_map(|(k, v)| clean(v.as_ref()).map(|v| format!("&{k}={}", percent_encode(v))))
        .collect()
    }
}

fn is_date(s: &str) -> bool {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

fn percent_encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `/admin/audit`: the log, newest first.
async fn list(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: CurrentUser,
    query: web::Query<ListQuery>,
) -> AppResult {
    require_reader(&user)?;
    let db = req.db();
    let page = query.page.unwrap_or(1).max(1);
    let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM fse_audit_log");
    query.apply(&mut count);
    let total: i64 = count.build_query_scalar().fetch_one(&db).await?;
    let mut select = QueryBuilder::<Sqlite>::new(format!("SELECT {COLUMNS} FROM fse_audit_log"));
    query.apply(&mut select);
    select
        .push(" ORDER BY seq DESC LIMIT ")
        .push_bind(PER_PAGE)
        .push(" OFFSET ")
        .push_bind((page - 1).saturating_mul(PER_PAGE));
    let rows = select.build().fetch_all(&db).await?;
    let view = View::new(&data, &req);
    let entries = view.entries(&rows)?;
    let total_pages = (total + PER_PAGE - 1) / PER_PAGE;
    let tables: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT table_name FROM fse_audit_log WHERE table_name IS NOT NULL \
         ORDER BY table_name",
    )
    .fetch_all(&db)
    .await?;
    let actors: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor_id, MAX(actor_name), MAX(actor_email) FROM fse_audit_log \
         WHERE actor_id IS NOT NULL GROUP BY actor_id ORDER BY MAX(actor_email)",
    )
    .fetch_all(&db)
    .await?;
    let text = |v: &Option<String>| v.clone().unwrap_or_default();
    Ok(req
        .render_tpl(
            "admin/audit",
            &json!({
                "entries": entries,
                "total": total,
                "page": page,
                "total_pages": total_pages,
                "has_prev": page > 1,
                "has_next": page < total_pages,
                "prev_page": page - 1,
                "next_page": page + 1,
                "filters": {
                    "kind": text(&query.kind),
                    "actor": text(&query.actor),
                    "table": text(&query.table),
                    "row": text(&query.row),
                    "from": text(&query.from),
                    "to": text(&query.to),
                    "q": text(&query.q),
                    "request": text(&query.request),
                },
                "query": query.as_query(),
                "tables": tables
                    .into_iter()
                    .map(|(t,)| json!({ "name": view.table_label(&t), "value": t }))
                    .collect::<Vec<_>>(),
                "actors": actors
                    .into_iter()
                    .map(|(id, name, email)| json!({
                        "value": id.to_string(),
                        "name": name.or(email).unwrap_or_else(|| id.to_string()),
                    }))
                    .collect::<Vec<_>>(),
                "can_settings": user.is_admin(),
            }),
        )
        .await)
}

/// `/admin/audit/{seq}`: one entry, everything it holds.
async fn entry_page(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: CurrentUser,
    path: web::Path<i64>,
) -> AppResult {
    require_reader(&user)?;
    let db = req.db();
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM fse_audit_log WHERE seq = ?"
    ))
    .bind(*path)
    .fetch_optional(&db)
    .await?
    .ok_or_else(|| AppError::NotFound("no such entry".into()))?;
    let stored = chain::read(&row)?;
    let view = View::new(&data, &req);
    let mut same_request = Vec::new();
    if let Some(request) = stored.content.as_ref().and_then(|c| c.request_id.clone()) {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM fse_audit_log WHERE request_id = ? AND seq <> ? ORDER BY seq"
        ))
        .bind(request)
        .bind(stored.seq)
        .fetch_all(&db)
        .await?;
        same_request = view.entries(&rows)?;
    }
    Ok(req
        .render_tpl(
            "admin/audit/entry",
            &json!({
                "entry": view.entry(&stored),
                "same_request": same_request,
                "chain": {
                    "seq": stored.seq,
                    "hash": stored.hash,
                    "prev_hash": stored.prev_hash,
                    "content_hash": stored.content_hash,
                    "pruned_by": stored.pruned_by,
                },
            }),
        )
        .await)
}

/// `POST /admin/audit/verify`: checks the whole chain now.
async fn verify_page(req: HttpRequest, user: CurrentUser, audit: web::Data<Audit>) -> AppResult {
    require_reader(&user)?;
    let report = audit.verify(&req.db()).await?;
    Ok(req
        .render_tpl(
            "admin/audit/verify",
            &json!({
                "report": report,
                "fingerprint": audit.key.fingerprint(),
                "public_key": audit.key.public_key(),
            }),
        )
        .await)
}

/// `/admin/audit/export`: the whole chain as JSON Lines (a header line,
/// then one entry per line), to keep or to check elsewhere
/// (`./app audit-verify --file …`). The export itself is recorded first.
async fn export(req: HttpRequest, user: CurrentUser, audit: web::Data<Audit>) -> AppResult {
    require_reader(&user)?;
    let db = req.db();
    record(&db, Entry::system("exported").by(user.id())).await?;
    let genesis: Option<String> =
        sqlx::query_scalar("SELECT hash FROM fse_audit_log WHERE seq = 1")
            .fetch_optional(&db)
            .await?;
    let mut out = json!({
        "fse_audit_export": 1,
        "chain": genesis,
        "exported_at": chain::now(),
        "public_keys": audit.known_keys,
    })
    .to_string();
    out.push('\n');
    let mut after = 0i64;
    loop {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM fse_audit_log WHERE seq > ? ORDER BY seq LIMIT 5000"
        ))
        .bind(after)
        .fetch_all(&db)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let stored = chain::read(row)?;
            after = stored.seq;
            out.push_str(&super::commands::export_line(&stored).to_string());
            out.push('\n');
        }
    }
    let name = format!("audit-{}.jsonl", chrono::Utc::now().format("%Y-%m-%d"));
    Ok(HttpResponse::Ok()
        .content_type("application/x-ndjson; charset=utf-8")
        .insert_header((
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        ))
        .body(out))
}

/// The settings page's context.
async fn settings_context(req: &HttpRequest, audit: &Audit, extra: Value) -> AppResult<Value> {
    let db = req.db();
    let mut retentions = serde_json::Map::new();
    for category in super::RETENTION_CATEGORIES {
        let r = retention(&db, category).await?;
        let pending = r
            .from
            .as_deref()
            .and_then(chain::parse_at)
            .filter(|from| *from > chrono::Utc::now());
        retentions.insert(
            category.as_str().to_string(),
            json!({
                "requested": r.requested,
                "in_force": r.in_force(),
                "pending_from": pending.map(|p| p.format("%Y-%m-%d").to_string()),
            }),
        );
    }
    let mut ctx = json!({
        "history_for_readers": history_for_readers(&db).await?,
        "digest": super::digest_enabled(&db).await?,
        "retention": retentions,
        "min_days": MIN_RETENTION_DAYS,
        "delay_days": RETENTION_DELAY_DAYS,
        "fingerprint": audit.key.fingerprint(),
        "public_key": audit.key.public_key(),
        "errors": [],
        "saved": req.query_string().contains("saved=1"),
    });
    if let (Some(ctx), Value::Object(extra)) = (ctx.as_object_mut(), extra) {
        ctx.extend(extra);
    }
    Ok(ctx)
}

/// `/admin/audit/settings` (admins).
async fn settings_page(req: HttpRequest, user: CurrentUser, audit: web::Data<Audit>) -> AppResult {
    if !user.is_admin() {
        return Err(AppError::NoAuth);
    }
    let ctx = settings_context(&req, &audit, json!({})).await?;
    Ok(req.render_tpl("admin/audit/settings", &ctx).await)
}

#[derive(Debug, Deserialize)]
struct SettingsForm {
    history_for_readers: Option<String>,
    digest: Option<String>,
    retention_change: Option<String>,
    retention_access: Option<String>,
}

/// Saves the settings; every change goes into the log.
async fn settings_save(
    req: HttpRequest,
    data: web::Data<AppData>,
    user: CurrentUser,
    audit: web::Data<Audit>,
    form: web::Form<SettingsForm>,
) -> AppResult {
    if !user.is_admin() {
        return Err(AppError::NoAuth);
    }
    let db = req.db();
    let checked = |v: &Option<String>| v.as_deref().is_some_and(|v| v == "true" || v == "on");
    let mut errors: Vec<&str> = Vec::new();
    let mut days = Vec::new();
    for (category, raw) in [
        (Kind::Change, &form.retention_change),
        (Kind::Access, &form.retention_access),
    ] {
        let value = raw.as_deref().map(str::trim).unwrap_or_default();
        match value.parse::<i64>() {
            _ if value.is_empty() => days.push((category, None)),
            Ok(d) if d >= MIN_RETENTION_DAYS => days.push((category, Some(d))),
            _ => errors.push(category.as_str()),
        }
    }
    if !errors.is_empty() {
        let ctx = settings_context(&req, &audit, json!({ "errors": errors })).await?;
        return Ok(req.render_tpl("admin/audit/settings", &ctx).await);
    }
    for (category, d) in days {
        if let Err(RetentionError::BelowMinimum) =
            super::set_retention(&db, category, d, user.id()).await?
        {
            return Err(AppError::BadRequest("retention below the minimum".into()));
        }
    }
    let readers = checked(&form.history_for_readers);
    if readers != history_for_readers(&db).await? {
        super::set_flag(&db, settings_keys::HISTORY_FOR_READERS, readers, user.id()).await?;
    }
    let digest = checked(&form.digest);
    if digest != super::digest_enabled(&db).await? {
        super::set_flag(&db, settings_keys::DIGEST, digest, user.id()).await?;
    }
    Ok(HttpResponse::SeeOther()
        .append_header((
            header::LOCATION,
            format!("{}/admin/audit/settings?saved=1", data.lang_prefix(&req)),
        ))
        .finish())
}

/// The last entries about one record, for its page — `None` when the app
/// has no audit log or this user may not see it.
pub(crate) async fn history(
    req: &HttpRequest,
    data: &AppData,
    user: &CurrentUser,
    table: &str,
    row_id: i64,
) -> AppResult<Option<Value>> {
    if !super::active() {
        return Ok(None);
    }
    let db = req.db();
    if !chain::has_schema(&db).await?
        || !(user.has_permission(READ_PERMISSION) || history_for_readers(&db).await?)
    {
        return Ok(None);
    }
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM fse_audit_log WHERE table_name = ? AND row_id = ? \
         ORDER BY seq DESC LIMIT ?"
    ))
    .bind(table)
    .bind(row_id)
    .bind(HISTORY)
    .fetch_all(&db)
    .await?;
    let view = View::new(data, req);
    Ok(Some(json!({
        "entries": view.entries(&rows)?,
        "all": user.has_permission(READ_PERMISSION),
        "link": format!("{}/admin/audit?table={table}&row={row_id}", data.lang_prefix(req)),
    })))
}

/// An account's own sign-ins and security events (the platform's chain),
/// for its settings page — `None` without the audit log.
pub(crate) async fn account_history(
    req: &HttpRequest,
    db: &sqlx::SqlitePool,
    account: i64,
) -> AppResult<Option<Value>> {
    if !super::active() || !chain::has_schema(db).await? {
        return Ok(None);
    }
    let Some(data) = req.app_data::<web::Data<AppData>>() else {
        return Ok(None);
    };
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM fse_audit_log WHERE kind = 'access' AND \
         ((table_name = 'users' AND row_id = ?) OR actor_id = ?) ORDER BY seq DESC LIMIT 30"
    ))
    .bind(account)
    .bind(account)
    .fetch_all(db)
    .await?;
    let view = View::new(data, req);
    Ok(Some(Value::Array(view.entries(&rows)?)))
}

/// Turns stored entries into what the pages show, in the request's
/// language.
struct View<'a> {
    lang: String,
    t: Option<&'a Value>,
    prefix: String,
}

impl<'a> View<'a> {
    fn new(data: &'a AppData, req: &HttpRequest) -> Self {
        let lang = data.request_lang(req);
        Self {
            t: data.locales.get(&lang),
            prefix: data.lang_prefix(req),
            lang,
        }
    }

    fn entries(&self, rows: &[sqlx::sqlite::SqliteRow]) -> Result<Vec<Value>, sqlx::Error> {
        rows.iter()
            .map(|row| chain::read(row).map(|e| self.entry(&e)))
            .collect()
    }

    fn table_label(&self, table: &str) -> String {
        self.t
            .and_then(|t| t["models"][table]["title"].as_str())
            .map_or_else(|| crate::models::humanize(table), str::to_string)
    }

    fn field_label(&self, table: Option<&str>, field: &str) -> String {
        table
            .and_then(|table| {
                self.t
                    .and_then(|t| t["models"][table]["fields"][field].as_str())
            })
            .map_or_else(|| crate::models::humanize(field), str::to_string)
    }

    fn shown(&self, value: &Value) -> String {
        let word = |key: &str, fallback: &str| {
            self.t
                .and_then(|t| t["audit"]["values"][key].as_str())
                .unwrap_or(fallback)
                .to_string()
        };
        match value {
            Value::Null => word("empty", "—"),
            Value::Bool(true) => word("yes", "yes"),
            Value::Bool(false) => word("no", "no"),
            Value::String(s) if s.is_empty() => word("empty", "—"),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    /// `[{field, label, old, new, redacted}]` of an entry's changes.
    fn changes(&self, table: Option<&str>, data: &Value) -> Vec<Value> {
        data["changes"]
            .as_array()
            .map(|changes| {
                changes
                    .iter()
                    .map(|ch| {
                        let field = ch["field"].as_str().unwrap_or_default();
                        json!({
                            "field": field,
                            "label": self.field_label(table, field),
                            "old": self.shown(&ch["old"]),
                            "new": self.shown(&ch["new"]),
                            "redacted": ch["changed"] == true,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `[{field, label, value}]` of an entry's values (a created or
    /// deleted record).
    fn values(&self, table: Option<&str>, data: &Value) -> Vec<Value> {
        data["values"]
            .as_object()
            .map(|values| {
                values
                    .iter()
                    .map(|(field, value)| {
                        json!({
                            "field": field,
                            "label": self.field_label(table, field),
                            "value": self.shown(value),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn entry(&self, e: &Stored) -> Value {
        let local = chain::parse_at(&e.at).map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        });
        let at_display = local.map_or_else(
            || json!(e.at),
            |l| crate::filters::format("datetime", &json!(l), &self.lang, None),
        );
        let Some(c) = &e.content else {
            return json!({
                "seq": e.seq,
                "at": e.at,
                "at_display": at_display,
                "kind": e.kind,
                "action": "",
                "actor": "",
                "summary": "",
                "changes": [],
                "values": [],
                "emptied": true,
            });
        };
        let table = c.table_name.as_deref();
        let changes = self.changes(table, &c.data);
        let values = self.values(table, &c.data);
        let summary = changes
            .iter()
            .filter_map(|ch| ch["label"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let link = table.and_then(|table| {
            let meta = crate::models::model(table)?;
            if meta.parent().is_some() || c.action == "delete" {
                return None;
            }
            Some(format!("{}{}/{}", self.prefix, meta.base_path(), c.row_id?))
        });
        let actor = c
            .actor_name
            .clone()
            .or_else(|| c.actor_email.clone())
            .unwrap_or_default();
        let detail = |key: &str| c.data[key].as_str().unwrap_or_default().to_string();
        json!({
            "seq": e.seq,
            "at": e.at,
            "at_display": at_display,
            "kind": e.kind,
            "action": c.action,
            "actor_id": c.actor_id,
            "actor": actor,
            "actor_email": c.actor_email.clone().unwrap_or_default(),
            "via": c.via,
            "request_id": c.request_id.clone().unwrap_or_default(),
            "ip": c.ip.clone().unwrap_or_default(),
            "user_agent": c.user_agent.clone().unwrap_or_default(),
            "table_name": c.table_name.clone().unwrap_or_default(),
            "table_label": table.map(|t| self.table_label(t)).unwrap_or_default(),
            "row_id": c.row_id,
            "row_title": c.row_title.clone().unwrap_or_default(),
            "link": link.unwrap_or_default(),
            "changes": changes,
            "values": values,
            "summary": summary,
            "reason": detail("reason"),
            "email": detail("email"),
            "role": detail("role"),
            "detail": chain::canonical(&c.data),
            "emptied": false,
        })
    }
}
