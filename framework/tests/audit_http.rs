//! The audit log over the production stack: what the generated pages record
//! — values on create, old → new on update, the whole row on delete, row
//! actions and links — who did it and how, secret columns only as
//! "changed", and a change and its entry as one write.

#![deny(warnings)]

use actix_web::HttpResponse;
use full_stack_engine::audit::AuditLog;
use full_stack_engine::models::{ActionCx, AppResult};
use full_stack_engine::prelude::{insert, model, update};
use full_stack_engine::testing::{TestApp, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::{Value, json};

define_roles! {
    (Boss, "boss", ["all"]),
    (Clerk, "clerk", ["au_items.read", "au_items.write"]),
    (Locked, "locked", ["none"]),
}

#[model(access_scope)]
pub struct AuCompany {
    pub id: i64,
    #[ui(list)]
    pub name: String,
}

/// Belongs to its companies; has a secret and an action.
#[model(scoped_through = AuItemCompany, actions(rotate))]
pub struct AuItem {
    pub id: i64,
    #[orm(unique)]
    #[ui(list)]
    pub sku: String,
    pub name: String,
    #[orm(default = 0)]
    pub price: f64,
    pub api_token: Option<String>,
}

impl AuItem {
    pub async fn rotate(&self, cx: ActionCx<'_>) -> AppResult<()> {
        let id = self.id;
        update!(AuItem, cx.db, id == id; api_token = "new-secret", price = 9.5).await?;
        Ok(())
    }
}

#[model(parent = item_id, scoped_by = company_id, path = "companies")]
#[orm(unique(item_id, company_id))]
pub struct AuItemCompany {
    pub id: i64,
    #[orm(references(AuItem, on_delete = cascade))]
    pub item_id: i64,
    #[orm(references(AuCompany, on_delete = restrict))]
    #[ui(create_only)]
    pub company_id: i64,
}

#[model]
pub struct AuTag {
    pub id: i64,
    #[ui(list)]
    pub label: String,
}

#[model(link = item_id, path = "tags")]
pub struct AuItemTag {
    #[orm(primary_key, references(AuItem, on_delete = cascade))]
    pub item_id: i64,
    #[orm(primary_key, references(AuTag, on_delete = cascade))]
    pub tag_id: i64,
}

/// Kept out of the log.
#[model(no_audit)]
pub struct AuScratch {
    pub id: i64,
    pub note: String,
}

fn theme() -> Theme {
    let mut theme = Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap());
    for (name, body) in [
        ("error", "ERROR {{ status }}"),
        ("public/error", "PUBLIC ERROR {{ status }}"),
        ("login", "LOGIN"),
        ("fse/list", "LIST"),
        (
            "fse/form",
            "FORM {% for e in errors %}{{ e.field }}={{ e.code }};{% endfor %}\
             {% if history is defined %}HISTORY {% for e in history.entries %}{{ e.action }};{% endfor %}\
             all={{ history.all }}{% endif %}",
        ),
        ("fse/links", "LINKS"),
        (
            "admin/audit",
            "AUDIT total={{ total }} {% for e in entries %}E{{ e.seq }} {{ e.action }} \
             {{ e.table_name }} {{ e.summary }};{% endfor %} settings={{ can_settings }}",
        ),
        (
            "admin/audit/entry",
            "ENTRY {{ entry.action }} {% for c in entry.changes %}{{ c.field }}:{{ c.old }}>{{ c.new }};\
             {% endfor %}SAME {% for e in same_request %}{{ e.table_name }};{% endfor %}",
        ),
        (
            "admin/audit/verify",
            "VERIFY ok={{ report.ok }} entries={{ report.entries }}",
        ),
        (
            "admin/audit/settings",
            "AUDIT SETTINGS readers={{ history_for_readers }} digest={{ digest }} \
             change={{ retention.change.requested | default(value='forever') }} \
             pending={{ retention.change.pending_from | default(value='') }} \
             errors={{ errors | join(sep=',') }} saved={{ saved }}",
        ),
    ] {
        theme = theme.with_file(&format!("{name}.html"), body);
    }
    theme
}

struct Fixture {
    app: TestApp,
    boss: TestUser,
    alpha: i64,
}

async fn fixture() -> Fixture {
    let app = TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(|cfg| {
                cfg.route(
                    "/probe/ok",
                    actix_web::web::get().to(|| async { HttpResponse::Ok().finish() }),
                );
            })
            .models::<AppRole>()
            .audit_log(AuditLog::default()),
    )
    .await;
    let source = include_str!("audit_http.rs");
    let schema =
        fse_schema::parse::parse_sources(&[("audit_http.rs".to_string(), source.to_string())])
            .unwrap();
    for table in &schema.tables {
        let mut statements = vec![fse_schema::sql::create_table_sql(table)];
        statements.extend(fse_schema::sql::composite_index_sqls(table));
        for sql in statements {
            sqlx::query(&sql).execute(&app.db).await.unwrap();
        }
    }
    sqlx::query(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL, \
         first_name TEXT, last_name TEXT)",
    )
    .execute(&app.db)
    .await
    .unwrap();
    let boss = app.user("boss@audit.test", AppRole::Boss).await;
    sqlx::query("UPDATE users SET first_name = 'Bea', last_name = 'Boss' WHERE id = ?")
        .bind(boss.id)
        .execute(&app.db)
        .await
        .unwrap();
    let alpha = insert!(AuCompany, &app.db, name = "Alpha".to_string())
        .await
        .unwrap()
        .id;
    Fixture { app, boss, alpha }
}

/// The log's entries about `table`, oldest first, as JSON.
async fn entries(f: &Fixture, table: &str) -> Vec<Value> {
    use sqlx::Row as _;
    let rows = sqlx::query(
        "SELECT kind, action, row_id, row_title, data, actor_name, actor_email, via, request_id \
         FROM fse_audit_log WHERE table_name = ? ORDER BY seq",
    )
    .bind(table)
    .fetch_all(&f.app.db)
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            let text = |c: &str| row.get::<Option<String>, _>(c);
            json!({
                "kind": text("kind"),
                "action": text("action"),
                "row_id": row.get::<Option<i64>, _>("row_id"),
                "title": text("row_title"),
                "data": serde_json::from_str::<Value>(&text("data").unwrap()).unwrap(),
                "actor_name": text("actor_name"),
                "actor_email": text("actor_email"),
                "via": text("via"),
                "request_id": text("request_id"),
            })
        })
        .collect()
}

async fn create_item(f: &Fixture, sku: &str) -> i64 {
    let alpha = f.alpha.to_string();
    let res = f
        .app
        .post("/admin/au_items/create")
        .as_user(&f.boss)
        .form(&[
            ("sku", sku),
            ("name", "Bolt"),
            ("price", "1.5"),
            ("company_id", &alpha),
        ])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    res.created_id().unwrap()
}

#[actix_web::test]
async fn a_new_record_is_logged_with_its_values_and_who_made_it() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let items = entries(&f, "au_items").await;
    assert_eq!(items.len(), 1, "{items:?}");
    let e = &items[0];
    assert_eq!(
        (e["kind"].as_str(), e["action"].as_str()),
        (Some("change"), Some("create"))
    );
    assert_eq!(e["row_id"], id);
    assert_eq!(e["title"], "B-1");
    assert_eq!(e["data"]["values"]["name"], "Bolt");
    assert_eq!(e["data"]["values"]["price"], 1.5);
    assert_eq!(e["actor_name"], "Bea Boss");
    assert_eq!(e["actor_email"], "boss@audit.test");
    assert_eq!(e["via"], "web");
    // Its first company row came with it: same request, its own entry.
    let rows = entries(&f, "au_item_companies").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["data"]["values"]["company_id"], f.alpha);
    assert!(e["request_id"].is_string());
    assert_eq!(rows[0]["request_id"], e["request_id"]);
}

#[actix_web::test]
async fn an_update_logs_old_and_new_of_what_changed_only() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let save = async |name: &str, price: &str| {
        let res = f
            .app
            .post(&format!("/admin/au_items/{id}"))
            .as_user(&f.boss)
            .form(&[("sku", "B-1"), ("name", name), ("price", price)])
            .send()
            .await;
        assert_eq!(res.status, 302, "{}", res.body);
    };
    save("Big bolt", "1.5").await;
    // Saved again without a change: nothing to log.
    save("Big bolt", "1.5").await;
    let items = entries(&f, "au_items").await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[1]["action"], "update");
    assert_eq!(
        items[1]["data"]["changes"],
        json!([{"field": "name", "old": "Bolt", "new": "Big bolt"}])
    );
}

#[actix_web::test]
async fn a_delete_keeps_the_whole_record_in_the_log() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let res = f
        .app
        .delete(&format!("/admin/au_items/{id}"))
        .as_user(&f.boss)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let items = entries(&f, "au_items").await;
    let last = items.last().unwrap();
    assert_eq!(last["action"], "delete");
    assert_eq!(last["title"], "B-1");
    assert_eq!(last["data"]["values"]["sku"], "B-1");
    assert_eq!(last["data"]["values"]["name"], "Bolt");
}

#[actix_web::test]
async fn actions_log_what_they_changed_and_secrets_stay_out() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let res = f
        .app
        .post(&format!("/admin/au_items/{id}/actions/rotate"))
        .as_user(&f.boss)
        .form(&[])
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
    let items = entries(&f, "au_items").await;
    let last = items.last().unwrap();
    assert_eq!(last["action"], "action");
    assert_eq!(last["data"]["action"], "rotate");
    let changes = last["data"]["changes"].as_array().unwrap();
    assert!(
        changes.contains(&json!({"field": "price", "old": 1.5, "new": 9.5})),
        "{changes:?}"
    );
    assert!(
        changes.contains(&json!({"field": "api_token", "changed": true})),
        "{changes:?}"
    );
    // Nowhere in the log.
    let found: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fse_audit_log WHERE data LIKE '%new-secret%'")
            .fetch_one(&f.app.db)
            .await
            .unwrap();
    assert_eq!(found, 0);
}

#[actix_web::test]
async fn links_are_logged_on_the_owner() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let tag = insert!(AuTag, &f.app.db, label = "Steel".to_string())
        .await
        .unwrap()
        .id;
    let res = f
        .app
        .post(&format!("/admin/au_items/{id}/tags"))
        .as_user(&f.boss)
        .form(&[("id", tag.to_string().as_str())])
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
    let res = f
        .app
        .delete(&format!("/admin/au_items/{id}/tags/{tag}"))
        .as_user(&f.boss)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let items = entries(&f, "au_items").await;
    let actions: Vec<&str> = items
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["create", "link_added", "link_removed"]);
    assert_eq!(items[1]["data"]["other_title"], "Steel");
}

#[actix_web::test]
async fn no_audit_models_stay_out() {
    let f = fixture().await;
    let res = f
        .app
        .post("/admin/au_scratches/create")
        .as_user(&f.boss)
        .form(&[("note", "draft")])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    assert!(entries(&f, "au_scratches").await.is_empty());
}

/// A change whose entry can't be written doesn't happen.
#[actix_web::test]
async fn no_change_without_its_entry() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    sqlx::query("ALTER TABLE fse_audit_log RENAME TO fse_audit_log_gone")
        .execute(&f.app.db)
        .await
        .unwrap();
    let res = f
        .app
        .post(&format!("/admin/au_items/{id}"))
        .as_user(&f.boss)
        .form(&[("sku", "B-1"), ("name", "Changed"), ("price", "2")])
        .send()
        .await;
    assert_eq!(res.status, 500);
    let name: String = sqlx::query_scalar("SELECT name FROM au_items WHERE id = ?")
        .bind(id)
        .fetch_one(&f.app.db)
        .await
        .unwrap();
    assert_eq!(name, "Bolt");
}

#[actix_web::test]
async fn the_whole_log_verifies() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let res = f
        .app
        .post(&format!("/admin/au_items/{id}"))
        .as_user(&f.boss)
        .form(&[("sku", "B-1"), ("name", "Nut"), ("price", "3")])
        .send()
        .await;
    assert_eq!(res.status, 302);
    f.app.run_command("audit-checkpoint", &[]).await.unwrap();
    f.app.run_command("audit-verify", &[]).await.unwrap();
    // And a broken one doesn't.
    sqlx::query("DROP TRIGGER fse_audit_log_only_prune")
        .execute(&f.app.db)
        .await
        .unwrap();
    sqlx::query("UPDATE fse_audit_log SET row_title = 'X' WHERE action = 'update'")
        .execute(&f.app.db)
        .await
        .unwrap();
    assert!(f.app.run_command("audit-verify", &[]).await.is_err());
}

#[actix_web::test]
async fn the_protokoll_needs_its_permission_and_filters() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let clerk = f.app.user("clerk@audit.test", AppRole::Clerk).await;
    assert_eq!(
        f.app
            .get("/admin/audit")
            .as_user(&clerk)
            .send()
            .await
            .status,
        404
    );

    let page = f.app.get("/admin/audit").as_user(&f.boss).send().await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("create au_items"), "{}", page.body);
    assert!(page.body.contains("settings=true"), "{}", page.body);
    let page = f
        .app
        .get(&format!(
            "/admin/audit?table=au_item_companies&kind=change&row={}",
            id + 100
        ))
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("total=0"), "{}", page.body);
    let page = f
        .app
        .get("/admin/audit?table=au_item_companies")
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("total=1"), "{}", page.body);
    let page = f
        .app
        .get("/admin/audit?q=B-1")
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("total=1"), "{}", page.body);
}

#[actix_web::test]
async fn an_entry_shows_its_changes_and_its_request() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM fse_audit_log WHERE table_name = 'au_items' AND action = 'create'",
    )
    .fetch_one(&f.app.db)
    .await
    .unwrap();
    let page = f
        .app
        .get(&format!("/admin/audit/{seq}"))
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("ENTRY create"), "{}", page.body);
    assert!(
        page.body.contains("SAME au_item_companies;"),
        "{}",
        page.body
    );
    let res = f
        .app
        .post(&format!("/admin/au_items/{id}"))
        .as_user(&f.boss)
        .form(&[("sku", "B-1"), ("name", "Nut"), ("price", "1.5")])
        .send()
        .await;
    assert_eq!(res.status, 302);
    let page = f
        .app
        .get(&format!("/admin/audit/{}", seq + 2))
        .as_user(&f.boss)
        .send()
        .await;
    assert!(
        page.body.contains("ENTRY update name:Bolt>Nut;"),
        "{}",
        page.body
    );
}

#[actix_web::test]
async fn checking_and_exporting_the_log() {
    let f = fixture().await;
    create_item(&f, "B-1").await;
    let page = f
        .app
        .post("/admin/audit/verify")
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("VERIFY ok=true"), "{}", page.body);

    let export = f
        .app
        .get("/admin/audit/export")
        .as_user(&f.boss)
        .send()
        .await;
    assert_eq!(export.status, 200);
    assert!(
        export
            .headers
            .get("content-disposition")
            .is_some_and(|v| v.to_str().unwrap().contains("attachment")),
    );
    // The export recorded itself, and verifies on its own.
    assert!(
        export.body.contains("\"action\":\"exported\""),
        "{}",
        export.body
    );
    let path = std::env::temp_dir().join(format!("audit-http-export-{}.jsonl", std::process::id()));
    std::fs::write(&path, &export.body).unwrap();
    f.app
        .run_command("audit-verify", &["--file", path.to_str().unwrap()])
        .await
        .unwrap();
    std::fs::write(&path, export.body.replacen("Bolt", "Belt", 1)).unwrap();
    assert!(
        f.app
            .run_command("audit-verify", &["--file", path.to_str().unwrap()])
            .await
            .is_err()
    );
    let _ = std::fs::remove_file(&path);

    sqlx::query("DROP TRIGGER fse_audit_log_only_prune")
        .execute(&f.app.db)
        .await
        .unwrap();
    sqlx::query("UPDATE fse_audit_log SET ip = '198.51.100.1' WHERE seq = 2")
        .execute(&f.app.db)
        .await
        .unwrap();
    let page = f
        .app
        .post("/admin/audit/verify")
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("VERIFY ok=false"), "{}", page.body);
}

#[actix_web::test]
async fn settings_guard_the_retention_and_the_history() {
    let f = fixture().await;
    let id = create_item(&f, "B-1").await;
    let clerk = f.app.user("clerk@audit.test", AppRole::Clerk).await;
    assert_eq!(
        f.app
            .get("/admin/audit/settings")
            .as_user(&clerk)
            .send()
            .await
            .status,
        404
    );
    // Readers of a record see its history by default.
    let form = f
        .app
        .get(&format!("/admin/au_items/{id}"))
        .as_user(&clerk)
        .send()
        .await;
    assert!(
        form.body.contains("HISTORY create;all=false"),
        "{}",
        form.body
    );

    let save = async |fields: &[(&str, &str)]| {
        f.app
            .post("/admin/audit/settings")
            .as_user(&f.boss)
            .form(fields)
            .send()
            .await
    };
    // Below the minimum: refused.
    let res = save(&[("history_for_readers", "true"), ("retention_change", "30")]).await;
    assert!(res.body.contains("errors=change"), "{}", res.body);
    // 120 days: accepted, and pending for the delay (a shortening from
    // "forever").
    let res = save(&[("history_for_readers", "true"), ("retention_change", "120")]).await;
    assert_eq!(res.status, 303, "{}", res.body);
    let page = f
        .app
        .get("/admin/audit/settings")
        .as_user(&f.boss)
        .send()
        .await;
    assert!(page.body.contains("change=120"), "{}", page.body);
    assert!(!page.body.contains("pending= "), "{}", page.body);
    // History for readers off: the clerk no longer sees it, the boss does.
    let res = save(&[("retention_change", "120")]).await;
    assert_eq!(res.status, 303);
    let form = f
        .app
        .get(&format!("/admin/au_items/{id}"))
        .as_user(&clerk)
        .send()
        .await;
    assert!(!form.body.contains("HISTORY"), "{}", form.body);
    let form = f
        .app
        .get(&format!("/admin/au_items/{id}"))
        .as_user(&f.boss)
        .send()
        .await;
    assert!(form.body.contains("HISTORY"), "{}", form.body);
    // Every change of the settings is in the log.
    let changes: Vec<String> =
        sqlx::query_scalar("SELECT action FROM fse_audit_log WHERE kind = 'system' ORDER BY seq")
            .fetch_all(&f.app.db)
            .await
            .unwrap();
    assert_eq!(changes, ["retention_changed", "setting_changed"]);
}
