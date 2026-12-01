//! `scoped_through` over the production stack: rows that belong to one or
//! more companies through a nested model holding one row per company — an
//! item master several companies use, each with its own part of the item.
//!
//! An item is visible when one of its company rows is inside the user's
//! read reach, changeable only when all of them are inside the write reach;
//! each company row is read and changed under its own company. Creating an
//! item names its first company; the last company row can't be deleted.

#![deny(warnings)]

use std::sync::Mutex;

use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::events::RowSaved;
use full_stack_engine::grants::{Catalog, Grants, Reach};
use full_stack_engine::models::{
    AppResult, CurrentUser, Db, FormData, FormErrors, ModelHooks, SaveCx, delete_as,
};
use full_stack_engine::prelude::{AuthUser, insert, model};
use full_stack_engine::tenancy::RequestDb as _;
use full_stack_engine::testing::{TestApp, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles, on_event};
use serde_json::json;

define_roles! {
    (Boss, "boss", ["all"]),
    // Everything from grants.
    (Staff, "staff", []),
    (Locked, "locked", ["none"]),
}

#[model(access_scope)]
pub struct StCompany {
    pub id: i64,
    #[ui(list)]
    pub name: String,
}

/// Filed under its companies by its company rows.
#[model(scoped_through = StItemCompany, api, hooks)]
pub struct StItem {
    pub id: i64,
    #[orm(unique)]
    #[ui(list)]
    pub sku: String,
    pub name: String,
}

/// A company's part of an item. Its table sorts before the item's, which
/// the catalog must not mistake for the group's owner.
#[model(parent = item_id, scoped_by = company_id, path = "companies", hooks)]
#[orm(unique(item_id, company_id))]
pub struct StItemCompany {
    pub id: i64,
    #[orm(references(StItem, on_delete = cascade))]
    pub item_id: i64,
    #[orm(references(StCompany, on_delete = restrict))]
    #[ui(list, create_only)]
    pub company_id: i64,
    #[orm(default = true)]
    #[ui(list)]
    pub active: bool,
}

/// A nested model without a scope of its own: changed with the item.
#[model(parent = item_id, path = "notes")]
pub struct StItemNote {
    pub id: i64,
    #[orm(references(StItem, on_delete = cascade))]
    pub item_id: i64,
    #[ui(list)]
    pub text: String,
}

/// Points at items: its item select offers the visible ones only.
#[model]
pub struct StOrderLine {
    pub id: i64,
    #[orm(references(StItem, on_delete = restrict))]
    pub item_id: i64,
    #[ui(list)]
    pub label: String,
}

#[model]
pub struct StSupplier {
    pub id: i64,
    #[ui(list)]
    pub name: String,
}

#[model(link = supplier_id)]
pub struct StSupplierItem {
    #[orm(primary_key, references(StSupplier, on_delete = cascade))]
    pub supplier_id: i64,
    #[orm(primary_key, references(StItem, on_delete = cascade))]
    pub item_id: i64,
}

/// The grants source: one permission, at a company or everywhere.
#[model(no_grants)]
pub struct StGrant {
    pub id: i64,
    pub user_id: i64,
    pub permission: String,
    pub company_id: Option<i64>,
}

/// Hooks and events, in order; tests filter by their own item's sku.
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn log(entry: String) {
    LOG.lock().unwrap().push(entry);
}

fn logged(needle: &str) -> Vec<String> {
    LOG.lock()
        .unwrap()
        .iter()
        .filter(|e| e.contains(needle))
        .cloned()
        .collect()
}

impl ModelHooks for StItem {
    async fn after_save(&self, _db: &Db, _user: &CurrentUser, created: bool) -> AppResult<()> {
        log(format!("{} item after_save {created}", self.sku));
        Ok(())
    }
}

impl ModelHooks for StItemCompany {
    async fn before_save(_form: &mut FormData, cx: SaveCx<'_, Self>) -> AppResult<FormErrors> {
        if let Some(item) = cx.parent_id {
            log(format!("item#{item} company before_save"));
        }
        Ok(Vec::new())
    }

    async fn after_save(&self, db: &Db, _user: &CurrentUser, created: bool) -> AppResult<()> {
        let sku = StItem::fetch(db, self.item_id).await?.map(|i| i.sku);
        log(format!(
            "{} company after_save {created}",
            sku.unwrap_or_default()
        ));
        Ok(())
    }
}

#[on_event]
async fn record_saves(event: &RowSaved, db: &Db) -> AppResult<()> {
    let item = match event.table {
        "st_items" => Some(event.id),
        "st_item_companies" => StItemCompany::fetch(db, event.id).await?.map(|c| c.item_id),
        _ => None,
    };
    if let Some(item) = item
        && let Some(item) = StItem::fetch(db, item).await?
    {
        log(format!("{} saved {}", item.sku, event.table));
    }
    Ok(())
}

async fn load(db: Db, user: CurrentUser) -> AppResult<Grants> {
    let mut grants = Grants::new();
    let rows = StGrant::find()
        .filter(StGrant::USER_ID.eq(user.id()))
        .fetch_all(&db)
        .await?;
    for row in rows {
        let reach = match row.company_id {
            Some(company) => Reach::at::<StCompany>(company),
            None => Reach::Everywhere,
        };
        grants.allow(row.permission, reach);
    }
    Ok(grants)
}

fn theme() -> Theme {
    let mut theme = Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap());
    for (name, body) in [
        ("error", "ERROR {{ status }}"),
        ("public/error", "PUBLIC ERROR {{ status }}"),
        ("login", "LOGIN"),
        (
            "fse/list",
            "LIST create={{ can_create }} total={{ total }} \
             {% for r in rows %}{{ r[meta.title_field] }}\
             {% if r.company_id is defined %}@{{ r.company_id }}{% endif %};{% endfor %}",
        ),
        (
            "fse/form",
            "FORM can_edit={{ can_edit }} can_delete={{ can_delete }} \
             {% for c in meta.form_columns %}{% if c.options %}OPTS {{ c.name }}:\
             {% for o in c.options %}{{ o.title }},{% endfor %};{% endif %}{% endfor %} \
             {% if is_new and row.company_id is defined %}SEL {{ row.company_id }};{% endif %}\
             {% for e in general_errors %}GENERAL {{ e }};{% endfor %}\
             {% for e in errors %}{{ e.field }}={{ e.code }};{% endfor %}",
        ),
        ("fse/links", "LINKS"),
    ] {
        theme = theme.with_file(&format!("{name}.html"), body);
    }
    theme
}

fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/probe/delete-item/{id}",
        web::post().to(
            |req: HttpRequest, user: AuthUser<AppRole>, path: web::Path<i64>| async move {
                let outcome = delete_as::<StItem>(&req.db(), &user.current(), *path).await;
                HttpResponse::Ok().body(format!("{outcome:?}"))
            },
        ),
    );
    cfg.route(
        "/probe/delete-company-row/{id}",
        web::post().to(
            |req: HttpRequest, user: AuthUser<AppRole>, path: web::Path<i64>| async move {
                let outcome = delete_as::<StItemCompany>(&req.db(), &user.current(), *path).await;
                HttpResponse::Ok().body(format!("{outcome:?}"))
            },
        ),
    );
    cfg.route(
        "/probe/catalog",
        web::get().to(|catalog: web::Data<Catalog>| async move {
            HttpResponse::Ok().json(catalog.groups())
        }),
    );
}

struct Fixture {
    app: TestApp,
    alpha: i64,
    beta: i64,
    /// At Alpha only.
    x: i64,
    /// At Beta only.
    y: i64,
    /// At Alpha and Beta.
    z: i64,
}

enum At {
    Everywhere,
    Company(i64),
}

async fn fixture() -> Fixture {
    let app = TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(routes)
            .models::<AppRole>()
            .grants(load),
    )
    .await;
    let source = include_str!("scoped_through_http.rs");
    let schema = fse_schema::parse::parse_sources(&[(
        "scoped_through_http.rs".to_string(),
        source.to_string(),
    )])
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
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL)",
    )
    .execute(&app.db)
    .await
    .unwrap();
    let db = &app.db;
    let alpha = insert!(StCompany, db, name = "Alpha".to_string())
        .await
        .unwrap()
        .id;
    let beta = insert!(StCompany, db, name = "Beta".to_string())
        .await
        .unwrap()
        .id;
    let item = async |sku: &str, companies: &[i64]| {
        let id = insert!(StItem, db, sku = sku.to_string(), name = sku.to_string())
            .await
            .unwrap()
            .id;
        for company in companies {
            insert!(StItemCompany, db, item_id = id, company_id = *company)
                .await
                .unwrap();
        }
        id
    };
    let x = item("X-1", &[alpha]).await;
    let y = item("Y-1", &[beta]).await;
    let z = item("Z-1", &[alpha, beta]).await;
    Fixture {
        app,
        alpha,
        beta,
        x,
        y,
        z,
    }
}

impl Fixture {
    async fn staff(&self, email: &str, grants: &[(&str, At)]) -> TestUser {
        let user = self.app.user(email, AppRole::Staff).await;
        for (permission, at) in grants {
            let company = match at {
                At::Everywhere => None,
                At::Company(id) => Some(*id),
            };
            insert!(
                StGrant,
                &self.app.db,
                user_id = user.id,
                permission = (*permission).to_string(),
                company_id = company
            )
            .await
            .unwrap();
        }
        user
    }

    async fn page(&self, user: &TestUser, uri: &str) -> String {
        let res = self.app.get(uri).as_user(user).send().await;
        assert_eq!(res.status, 200, "GET {uri}: {}", res.body);
        res.body
    }

    async fn status(&self, user: &TestUser, uri: &str) -> u16 {
        self.app.get(uri).as_user(user).send().await.status
    }

    async fn company_row(&self, item: i64, company: i64) -> i64 {
        StItemCompany::find()
            .filter(StItemCompany::ITEM_ID.eq(item))
            .filter(StItemCompany::COMPANY_ID.eq(company))
            .fetch_one(&self.app.db)
            .await
            .unwrap()
            .id
    }

    async fn companies_of(&self, item: i64) -> Vec<i64> {
        StItemCompany::find()
            .filter(StItemCompany::ITEM_ID.eq(item))
            .fetch_all(&self.app.db)
            .await
            .unwrap()
            .iter()
            .map(|c| c.company_id)
            .collect()
    }

    async fn item_count(&self, sku: &str) -> i64 {
        StItem::find()
            .filter(StItem::SKU.eq(sku))
            .count(&self.app.db)
            .await
            .unwrap()
    }
}

#[actix_web::test]
async fn an_item_is_seen_through_any_of_its_companies() {
    let f = fixture().await;
    let anna = f
        .staff(
            "anna@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.write", At::Company(f.alpha)),
                ("st_order_lines.read", At::Everywhere),
                ("st_order_lines.write", At::Everywhere),
                ("st_suppliers.read", At::Everywhere),
                ("st_suppliers.write", At::Everywhere),
            ],
        )
        .await;

    let list = f.page(&anna, "/admin/st_items").await;
    assert!(list.contains("X-1;") && list.contains("Z-1;"), "{list}");
    assert!(!list.contains("Y-1"), "{list}");
    assert_eq!(
        f.status(&anna, &format!("/admin/st_items/{}", f.y)).await,
        404
    );
    // The JSON API.
    let api = f
        .app
        .get("/api/st_items")
        .as_user(&anna)
        .send()
        .await
        .json();
    let skus: Vec<&str> = api["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["sku"].as_str().unwrap())
        .collect();
    assert_eq!(skus.len(), 2, "{api}");
    assert!(skus.contains(&"X-1") && skus.contains(&"Z-1"), "{api}");

    // Another model's item select, and what it accepts.
    let form = f.page(&anna, "/admin/st_order_lines/create").await;
    assert!(form.contains("OPTS item_id:"), "{form}");
    assert!(form.contains("X-1,") && form.contains("Z-1,"), "{form}");
    assert!(!form.contains("Y-1"), "{form}");
    let res = f
        .app
        .post("/admin/st_order_lines/create")
        .as_user(&anna)
        .form(&[("item_id", f.y.to_string().as_str()), ("label", "Sneaky")])
        .send()
        .await;
    assert!(res.body.contains("item_id=invalid_option"), "{}", res.body);

    // Link candidates.
    let supplier = insert!(StSupplier, &f.app.db, name = "Sup".to_string())
        .await
        .unwrap()
        .id;
    let candidates = f
        .app
        .get(&format!(
            "/admin/st_suppliers/{supplier}/st_supplier_items/candidates"
        ))
        .as_user(&anna)
        .send()
        .await
        .json();
    let titles: Vec<&str> = candidates["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles.len(), 2, "{candidates}");
    assert!(!titles.contains(&"Y-1"), "{candidates}");

    // A hand-written delete finds nothing it can't see.
    let res = f
        .app
        .post(&format!("/probe/delete-item/{}", f.y))
        .as_user(&anna)
        .send()
        .await;
    assert!(res.body.contains("NotFound"), "{}", res.body);

    // Everywhere, and the admin role: every item.
    let wide = f
        .staff("wide@through.test", &[("st_items.read", At::Everywhere)])
        .await;
    let boss = f.app.user("boss@through.test", AppRole::Boss).await;
    for user in [&wide, &boss] {
        let list = f.page(user, "/admin/st_items").await;
        assert!(list.contains("total=3"), "{list}");
    }
    // Without the read permission: nothing.
    let none = f.staff("none@through.test", &[]).await;
    assert_eq!(f.status(&none, "/admin/st_items").await, 404);
}

#[actix_web::test]
async fn shared_data_changes_only_with_write_at_every_company() {
    let f = fixture().await;
    let ben = f
        .staff(
            "ben@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.read", At::Company(f.beta)),
                ("st_items.write", At::Company(f.alpha)),
            ],
        )
        .await;
    let x_form = f.page(&ben, &format!("/admin/st_items/{}", f.x)).await;
    assert!(x_form.contains("can_edit=true can_delete=true"), "{x_form}");
    let z_form = f.page(&ben, &format!("/admin/st_items/{}", f.z)).await;
    assert!(
        z_form.contains("can_edit=false can_delete=false"),
        "{z_form}"
    );
    let res = f
        .app
        .post(&format!("/admin/st_items/{}", f.z))
        .as_user(&ben)
        .form(&[("sku", "Z-1"), ("name", "Renamed")])
        .send()
        .await;
    assert_eq!(res.status, 404);
    let res = f
        .app
        .delete(&format!("/admin/st_items/{}", f.z))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.status, 404);
    let res = f
        .app
        .post(&format!("/admin/st_items/{}", f.x))
        .as_user(&ben)
        .form(&[("sku", "X-1"), ("name", "Renamed X")])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);

    // Write at both companies, or everywhere: the shared item too.
    let carl = f
        .staff(
            "carl@through.test",
            &[
                ("st_items.read", At::Everywhere),
                ("st_items.write", At::Company(f.alpha)),
                ("st_items.write", At::Company(f.beta)),
            ],
        )
        .await;
    let z_form = f.page(&carl, &format!("/admin/st_items/{}", f.z)).await;
    assert!(z_form.contains("can_edit=true"), "{z_form}");
    let dora = f
        .staff(
            "dora@through.test",
            &[
                ("st_items.read", At::Everywhere),
                ("st_items.write", At::Everywhere),
                // An unrestricted reach picks any company it may read.
                ("st_companies.read", At::Everywhere),
            ],
        )
        .await;
    let res = f
        .app
        .delete(&format!("/admin/st_items/{}", f.z))
        .as_user(&dora)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    // Its company rows went with it.
    assert!(f.companies_of(f.z).await.is_empty());
}

#[actix_web::test]
async fn each_company_row_follows_its_own_company() {
    let f = fixture().await;
    let ben = f
        .staff(
            "ben@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.read", At::Company(f.beta)),
                ("st_items.write", At::Company(f.alpha)),
            ],
        )
        .await;
    let rows = f
        .page(&ben, &format!("/admin/st_items/{}/companies", f.z))
        .await;
    assert!(
        rows.contains(&format!("@{};", f.alpha)) && rows.contains(&format!("@{};", f.beta)),
        "{rows}"
    );
    let row_a = f.company_row(f.z, f.alpha).await;
    let row_b = f.company_row(f.z, f.beta).await;
    let form = f
        .page(&ben, &format!("/admin/st_items/{}/companies/{row_a}", f.z))
        .await;
    assert!(form.contains("can_edit=true"), "{form}");
    let form = f
        .page(&ben, &format!("/admin/st_items/{}/companies/{row_b}", f.z))
        .await;
    assert!(form.contains("can_edit=false"), "{form}");
    let res = f
        .app
        .post(&format!("/admin/st_items/{}/companies/{row_b}", f.z))
        .as_user(&ben)
        .form(&[])
        .send()
        .await;
    assert_eq!(res.status, 404);
    let res = f
        .app
        .post(&format!("/admin/st_items/{}/companies/{row_a}", f.z))
        .as_user(&ben)
        .form(&[])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    assert!(
        !StItemCompany::fetch(&f.app.db, row_a)
            .await
            .unwrap()
            .unwrap()
            .active
    );

    // Read at Alpha only: Beta's row doesn't exist for her, nor do the rows
    // of an item she can't see.
    let erin = f
        .staff(
            "erin@through.test",
            &[("st_items.read", At::Company(f.alpha))],
        )
        .await;
    let rows = f
        .page(&erin, &format!("/admin/st_items/{}/companies", f.z))
        .await;
    assert!(rows.contains("total=1"), "{rows}");
    assert_eq!(
        f.status(&erin, &format!("/admin/st_items/{}/companies/{row_b}", f.z))
            .await,
        404
    );
    assert_eq!(
        f.status(&erin, &format!("/admin/st_items/{}/companies", f.y))
            .await,
        404
    );
}

#[actix_web::test]
async fn a_company_is_added_only_inside_the_write_reach() {
    let f = fixture().await;
    let ben = f
        .staff(
            "ben@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.read", At::Company(f.beta)),
                ("st_items.write", At::Company(f.alpha)),
            ],
        )
        .await;
    let create = format!("/admin/st_items/{}/companies/create", f.y);
    let form = f.page(&ben, &create).await;
    assert!(form.contains("OPTS company_id:Alpha,;"), "{form}");
    let post = async |company: i64| {
        f.app
            .post(&create)
            .as_user(&ben)
            .form(&[("company_id", company.to_string().as_str())])
            .send()
            .await
    };
    let res = post(f.beta).await;
    assert!(
        res.body.contains("company_id=invalid_option"),
        "{}",
        res.body
    );
    let res = post(f.alpha).await;
    assert_eq!(res.status, 302, "{}", res.body);
    assert_eq!(f.companies_of(f.y).await.len(), 2);
    // The same company twice: a form error, not a constraint violation.
    let res = post(f.alpha).await;
    assert!(res.body.contains("company_id=not_unique"), "{}", res.body);

    // No write reach anywhere: no create.
    let reader = f
        .staff("reader@through.test", &[("st_items.read", At::Everywhere)])
        .await;
    assert_eq!(f.status(&reader, &create).await, 404);
}

#[actix_web::test]
async fn the_last_company_row_stays() {
    let f = fixture().await;
    let dora = f
        .staff(
            "dora@through.test",
            &[
                ("st_items.read", At::Everywhere),
                ("st_items.write", At::Everywhere),
                // An unrestricted reach picks any company it may read.
                ("st_companies.read", At::Everywhere),
            ],
        )
        .await;
    let only = f.company_row(f.x, f.alpha).await;
    let res = f
        .app
        .delete(&format!("/admin/st_items/{}/companies/{only}", f.x))
        .as_user(&dora)
        .send()
        .await;
    assert_eq!(res.status, 409, "{}", res.body);
    let body = res.json();
    assert_eq!(body["error"], "last_scope_row", "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("last one can't be deleted"),
        "{body}"
    );
    let res = f
        .app
        .post(&format!("/admin/st_items/{}/companies/{only}/delete", f.x))
        .as_user(&dora)
        .form(&[])
        .send()
        .await;
    assert_eq!(res.status, 409);
    assert!(res.body.contains("GENERAL last_scope_row;"), "{}", res.body);
    let res = f
        .app
        .post(&format!("/probe/delete-company-row/{only}"))
        .as_user(&dora)
        .send()
        .await;
    assert!(res.body.contains("last_scope_row"), "{}", res.body);
    assert_eq!(f.companies_of(f.x).await, [f.alpha]);

    // Of two, one may go — then the other is the last.
    let row_a = f.company_row(f.z, f.alpha).await;
    let row_b = f.company_row(f.z, f.beta).await;
    let res = f
        .app
        .delete(&format!("/admin/st_items/{}/companies/{row_a}", f.z))
        .as_user(&dora)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let res = f
        .app
        .delete(&format!("/admin/st_items/{}/companies/{row_b}", f.z))
        .as_user(&dora)
        .send()
        .await;
    assert_eq!(res.status, 409);
    assert_eq!(f.companies_of(f.z).await, [f.beta]);
}

#[actix_web::test]
async fn creating_an_item_names_its_first_company() {
    let f = fixture().await;
    let anna = f
        .staff(
            "anna@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.write", At::Company(f.alpha)),
            ],
        )
        .await;
    let form = f.page(&anna, "/admin/st_items/create").await;
    assert!(form.contains("OPTS company_id:Alpha,;"), "{form}");

    let post = async |fields: &[(&str, &str)]| {
        f.app
            .post("/admin/st_items/create")
            .as_user(&anna)
            .form(fields)
            .send()
            .await
    };
    let res = post(&[("sku", "N-1"), ("name", "New")]).await;
    assert!(res.body.contains("company_id=required"), "{}", res.body);
    let beta = f.beta.to_string();
    let res = post(&[("sku", "N-1"), ("name", "New"), ("company_id", &beta)]).await;
    assert!(
        res.body.contains("company_id=invalid_option"),
        "{}",
        res.body
    );
    assert_eq!(f.item_count("N-1").await, 0);

    let alpha = f.alpha.to_string();
    let res = post(&[("sku", "N-1"), ("name", "New"), ("company_id", &alpha)]).await;
    assert_eq!(res.status, 302, "{}", res.body);
    let id = res.created_id().unwrap();
    assert_eq!(f.companies_of(id).await, [f.alpha]);
    assert!(f.page(&anna, "/admin/st_items").await.contains("N-1;"));

    // Another error keeps the chosen company selected.
    let res = post(&[("sku", "N-1"), ("name", "Again"), ("company_id", &alpha)]).await;
    assert!(res.body.contains("sku=not_unique"), "{}", res.body);
    assert!(
        res.body.contains(&format!("SEL {};", f.alpha)),
        "{}",
        res.body
    );

    // Read-only: no create.
    let reader = f
        .staff("reader@through.test", &[("st_items.read", At::Everywhere)])
        .await;
    assert_eq!(f.status(&reader, "/admin/st_items/create").await, 404);
    let res = f
        .app
        .post("/admin/st_items/create")
        .as_user(&reader)
        .form(&[("sku", "R-1"), ("name", "R"), ("company_id", &alpha)])
        .send()
        .await;
    assert_eq!(res.status, 404);
    assert_eq!(f.item_count("R-1").await, 0);
}

/// The item and its first company row are one write: when the second
/// insert fails, the first is gone too — and nothing in between waits for
/// another connection (the test pool has one).
#[actix_web::test]
async fn an_item_without_its_company_row_is_never_stored() {
    let f = fixture().await;
    sqlx::query(
        "CREATE TRIGGER st_refuse BEFORE INSERT ON st_item_companies \
         WHEN (SELECT sku FROM st_items WHERE id = NEW.item_id) = 'FAIL' \
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&f.app.db)
    .await
    .unwrap();
    let dora = f
        .staff(
            "dora@through.test",
            &[
                ("st_items.read", At::Everywhere),
                ("st_items.write", At::Everywhere),
                // An unrestricted reach picks any company it may read.
                ("st_companies.read", At::Everywhere),
            ],
        )
        .await;
    let alpha = f.alpha.to_string();
    let res = f
        .app
        .post("/admin/st_items/create")
        .as_user(&dora)
        .form(&[("sku", "FAIL"), ("name", "Fail"), ("company_id", &alpha)])
        .send()
        .await;
    assert_eq!(res.status, 500, "{}", res.body);
    assert_eq!(f.item_count("FAIL").await, 0);
    // The connection is free again.
    let res = f
        .app
        .post("/admin/st_items/create")
        .as_user(&dora)
        .form(&[("sku", "OK-1"), ("name", "Ok"), ("company_id", &alpha)])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
}

#[actix_web::test]
async fn hooks_and_events_run_after_both_rows_are_stored() {
    let f = fixture().await;
    let dora = f
        .staff(
            "dora@through.test",
            &[
                ("st_items.read", At::Everywhere),
                ("st_items.write", At::Everywhere),
                // An unrestricted reach picks any company it may read.
                ("st_companies.read", At::Everywhere),
            ],
        )
        .await;
    let alpha = f.alpha.to_string();
    let res = f
        .app
        .post("/admin/st_items/create")
        .as_user(&dora)
        .form(&[
            ("sku", "HOOKS-1"),
            ("name", "Hooks"),
            ("company_id", &alpha),
        ])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    let id = res.created_id().unwrap();
    assert_eq!(
        logged("HOOKS-1"),
        [
            "HOOKS-1 item after_save true",
            "HOOKS-1 saved st_items",
            "HOOKS-1 company after_save true",
            "HOOKS-1 saved st_item_companies",
        ]
    );
    // The first company row isn't a form: its before_save doesn't run.
    assert!(logged(&format!("item#{id} ")).is_empty());
}

#[actix_web::test]
async fn a_child_without_a_scope_of_its_own_follows_the_item() {
    let f = fixture().await;
    let ben = f
        .staff(
            "ben@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_items.read", At::Company(f.beta)),
                ("st_items.write", At::Company(f.alpha)),
            ],
        )
        .await;
    assert_eq!(
        f.status(&ben, &format!("/admin/st_items/{}/notes/create", f.x))
            .await,
        200
    );
    assert_eq!(
        f.status(&ben, &format!("/admin/st_items/{}/notes/create", f.z))
            .await,
        404
    );
}

#[actix_web::test]
async fn the_catalog_names_the_group_after_the_item() {
    let f = fixture().await;
    let boss = f.app.user("boss@through.test", AppRole::Boss).await;
    let groups = f
        .app
        .get("/probe/catalog")
        .as_user(&boss)
        .send()
        .await
        .json();
    let groups = groups.as_array().unwrap();
    let items: Vec<_> = groups.iter().filter(|g| g["base"] == "st_items").collect();
    assert_eq!(items.len(), 1, "{groups:?}");
    assert_eq!(items[0]["table"], "st_items");
    assert_eq!(items[0]["scopes"], json!(["st_companies"]));
    assert!(
        !groups.iter().any(|g| g["table"] == "st_item_companies"),
        "{groups:?}"
    );
}

/// Visibility is a subquery, not a list of ids: far more items than SQLite
/// takes bind parameters still list, nest and fill selects.
#[actix_web::test]
async fn visibility_scales_past_the_bind_limit() {
    let f = fixture().await;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40000) \
         INSERT INTO st_items (sku, name) SELECT 'BULK-' || i, 'Bulk ' || i FROM n",
    )
    .execute(&f.app.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO st_item_companies (item_id, company_id, active) \
         SELECT id, ?, 1 FROM st_items WHERE sku LIKE 'BULK-%'",
    )
    .bind(f.alpha)
    .execute(&f.app.db)
    .await
    .unwrap();
    let anna = f
        .staff(
            "anna@through.test",
            &[
                ("st_items.read", At::Company(f.alpha)),
                ("st_order_lines.read", At::Everywhere),
                ("st_order_lines.write", At::Everywhere),
            ],
        )
        .await;
    let list = f.page(&anna, "/admin/st_items").await;
    assert!(list.contains("total=40002"), "{list}");
    f.page(&anna, &format!("/admin/st_items/{}/companies", f.x))
        .await;
    f.page(&anna, "/admin/st_order_lines/create").await;
}
