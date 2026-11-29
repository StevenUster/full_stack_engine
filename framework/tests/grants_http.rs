//! Grants over the production stack: permissions that come from data, each
//! reaching a company, a plant, or everywhere — the access model of an ERP
//! whose customers define their own roles and assign them per company/site.
//!
//! Companies are access scopes, plants lie within a company, invoices
//! belong to a company, stock to a plant, invoice lines nest under their
//! invoice, partners belong to everyone. The loader reads `gr_grants` rows
//! (permission + company or plant, or neither for everywhere).

#![deny(warnings)]

use std::collections::HashMap;
use std::sync::Mutex;

use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::grants::{Catalog, Grants, Reach};
use full_stack_engine::models::{ActionCx, AppResult, CurrentUser, Db, delete_as};
use full_stack_engine::prelude::{AuthUser, insert, model, update};
use full_stack_engine::tenancy::RequestDb as _;
use full_stack_engine::testing::{TestApp, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Boss, "boss", ["all"]),
    // Everything from grants.
    (Staff, "staff", []),
    // Reads every invoice through the role itself.
    (Auditor, "auditor", ["gr_invoices.read"]),
    (Locked, "locked", ["none"]),
}

#[model(access_scope)]
pub struct GrCompany {
    pub id: i64,
    #[ui(list)]
    pub name: String,
}

#[model(access_scope(within = company_id))]
pub struct GrPlant {
    pub id: i64,
    #[orm(references(GrCompany, on_delete = restrict))]
    #[ui(create_only)]
    pub company_id: i64,
    #[ui(list)]
    pub name: String,
}

#[model(scoped_by = company_id, api, actions(approve))]
pub struct GrInvoice {
    pub id: i64,
    #[orm(references(GrCompany, on_delete = restrict))]
    pub company_id: i64,
    #[ui(list)]
    pub title: String,
    #[orm(default = false)]
    pub approved: bool,
}

impl GrInvoice {
    pub async fn approve(&self, cx: ActionCx<'_>) -> AppResult<()> {
        let id = self.id;
        update!(GrInvoice, cx.db, id == id; approved = true).await?;
        Ok(())
    }
}

#[model(parent = invoice_id)]
pub struct GrLine {
    pub id: i64,
    #[orm(references(GrInvoice, on_delete = cascade))]
    pub invoice_id: i64,
    pub text: String,
}

#[model(scoped_by = plant_id)]
pub struct GrStock {
    pub id: i64,
    #[orm(references(GrPlant, on_delete = restrict))]
    pub plant_id: i64,
    #[ui(list)]
    pub item: String,
}

/// Belongs to everyone: a permission held anywhere reaches every row.
#[model]
pub struct GrPartner {
    pub id: i64,
    #[ui(list)]
    pub name: String,
}

#[model(link = invoice_id)]
pub struct GrInvoicePartner {
    #[orm(primary_key, references(GrInvoice, on_delete = cascade))]
    pub invoice_id: i64,
    #[orm(primary_key, references(GrPartner, on_delete = cascade))]
    pub partner_id: i64,
}

/// Admin-only: data can't grant it.
#[model(no_grants)]
pub struct GrSecret {
    pub id: i64,
    pub name: String,
}

/// The grants source: one permission, at a company, a plant or everywhere.
#[model(no_grants)]
pub struct GrGrant {
    pub id: i64,
    pub user_id: i64,
    pub permission: String,
    pub company_id: Option<i64>,
    pub plant_id: Option<i64>,
}

/// How often the loader ran, per user.
static LOADS: Mutex<Option<HashMap<i64, usize>>> = Mutex::new(None);

fn loads(user: i64) -> usize {
    LOADS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&user).copied())
        .unwrap_or(0)
}

async fn load(db: Db, user: CurrentUser) -> AppResult<Grants> {
    *LOADS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .entry(user.id())
        .or_default() += 1;
    let mut grants = Grants::new();
    let rows = GrGrant::find()
        .filter(GrGrant::USER_ID.eq(user.id()))
        .fetch_all(&db)
        .await?;
    for row in rows {
        let reach = match (row.company_id, row.plant_id) {
            (Some(company), _) => Reach::at::<GrCompany>(company),
            (None, Some(plant)) => Reach::at::<GrPlant>(plant),
            (None, None) => Reach::Everywhere,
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
            "LIST create={{ can_create }} \
             {% for r in rows %}{{ r[meta.title_field] }}\
             {% if r._actions is defined %}[{{ r._actions | join(sep=',') }}]{% endif %};{% endfor %} \
             {% for n in nav %}NAV {{ n.table }};{% endfor %}",
        ),
        (
            "fse/form",
            "FORM can_edit={{ can_edit }} can_delete={{ can_delete }} \
             actions={{ actions | join(sep=',') }} \
             {% for c in meta.form_columns %}{% if c.options %}OPTS {{ c.name }}:\
             {% for o in c.options %}{{ o.title }},{% endfor %};{% endif %}{% endfor %} \
             {% for e in general_errors %}GENERAL {{ e }};{% endfor %}\
             {% for e in errors %}{{ e.field }}={{ e.code }};{% endfor %} \
             {% for p in related %}REL {{ p.table }}={{ p.total }};{% endfor %}",
        ),
        ("fse/links", "LINKS"),
        (
            "probe",
            "PAGE {% for n in nav %}NAV {{ n.table }};{% endfor %}",
        ),
    ] {
        theme = theme.with_file(&format!("{name}.html"), body);
    }
    theme
}

fn routes(cfg: &mut web::ServiceConfig) {
    use full_stack_engine::prelude::RenderTplExt as _;
    // A hand-written delete: the same rules as the generated one.
    cfg.route(
        "/probe/delete/{id}",
        web::post().to(
            |req: HttpRequest, user: AuthUser<AppRole>, path: web::Path<i64>| async move {
                let outcome = delete_as::<GrInvoice>(&req.db(), &user.current(), *path).await;
                HttpResponse::Ok().body(format!("{outcome:?}"))
            },
        ),
    );
    // The role-agnostic extractor carries the grants too.
    cfg.route(
        "/probe/perm",
        web::get().to(|user: CurrentUser| async move {
            HttpResponse::Ok().body(format!(
                "read={} write={}",
                user.has_permission("gr_invoices.read"),
                user.has_permission("gr_invoices.write")
            ))
        }),
    );
    cfg.route(
        "/probe/allowed",
        web::get().to(|req: HttpRequest, user: CurrentUser| async move {
            let ids = user
                .allowed_ids::<GrPlant>(&req.db(), "gr_stocks.read")
                .await
                .unwrap();
            HttpResponse::Ok().body(format!("{ids:?}"))
        }),
    );
    cfg.route(
        "/probe/catalog",
        web::get().to(|catalog: web::Data<Catalog>| async move {
            HttpResponse::Ok().json(catalog.groups())
        }),
    );
    // A plain page: the sidebar still shows the granted sections.
    cfg.route(
        "/probe/page",
        web::get().to(|req: HttpRequest| async move { req.render_tpl("probe", &json!({})).await }),
    );
}

fn framework_app(with_grants: bool) -> FrameworkApp {
    let app = FrameworkApp::new()
        .theme(theme())
        .configure(routes)
        .models::<AppRole>()
        .permissions(["gr_reports.export", "gr_invoices.export"]);
    if with_grants { app.grants(load) } else { app }
}

struct Fixture {
    app: TestApp,
    company_a: i64,
    company_b: i64,
    plant_a1: i64,
    plant_a2: i64,
    plant_b1: i64,
    invoice_a: i64,
    invoice_b: i64,
    partner: i64,
}

async fn fixture_with(with_grants: bool) -> Fixture {
    let app = TestApp::new(framework_app(with_grants)).await;
    let source = include_str!("grants_http.rs");
    let schema =
        fse_schema::parse::parse_sources(&[("grants_http.rs".to_string(), source.to_string())])
            .unwrap();
    for table in &schema.tables {
        sqlx::query(&fse_schema::sql::create_table_sql(table))
            .execute(&app.db)
            .await
            .unwrap();
    }
    sqlx::query(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL)",
    )
    .execute(&app.db)
    .await
    .unwrap();
    let db = &app.db;
    let company = async |name: &str| {
        insert!(GrCompany, db, name = name.to_string())
            .await
            .unwrap()
            .id
    };
    let company_a = company("Alpha").await;
    let company_b = company("Beta").await;
    let plant = async |company_id: i64, name: &str| {
        insert!(
            GrPlant,
            db,
            company_id = company_id,
            name = name.to_string()
        )
        .await
        .unwrap()
        .id
    };
    let plant_a1 = plant(company_a, "Alpha North").await;
    let plant_a2 = plant(company_a, "Alpha South").await;
    let plant_b1 = plant(company_b, "Beta West").await;
    let invoice = async |company_id: i64, title: &str| {
        insert!(
            GrInvoice,
            db,
            company_id = company_id,
            title = title.to_string()
        )
        .await
        .unwrap()
        .id
    };
    let invoice_a = invoice(company_a, "Invoice Alpha").await;
    let invoice_b = invoice(company_b, "Invoice Beta").await;
    for (plant_id, item) in [
        (plant_a1, "Bolts A1"),
        (plant_a2, "Nuts A2"),
        (plant_b1, "Gears B1"),
    ] {
        insert!(GrStock, db, plant_id = plant_id, item = item.to_string())
            .await
            .unwrap();
    }
    let partner = insert!(GrPartner, db, name = "Partner Pat".to_string())
        .await
        .unwrap()
        .id;
    Fixture {
        app,
        company_a,
        company_b,
        plant_a1,
        plant_a2,
        plant_b1,
        invoice_a,
        invoice_b,
        partner,
    }
}

async fn fixture() -> Fixture {
    fixture_with(true).await
}

enum At {
    Everywhere,
    Company(i64),
    Plant(i64),
}

impl Fixture {
    /// A staff member with these grants.
    async fn staff(&self, email: &str, grants: &[(&str, At)]) -> TestUser {
        let user = self.app.user(email, AppRole::Staff).await;
        for (permission, at) in grants {
            self.grant(&user, permission, at).await;
        }
        user
    }

    async fn grant(&self, user: &TestUser, permission: &str, at: &At) {
        let (company, plant) = match at {
            At::Everywhere => (None, None),
            At::Company(id) => (Some(*id), None),
            At::Plant(id) => (None, Some(*id)),
        };
        insert!(
            GrGrant,
            &self.app.db,
            user_id = user.id,
            permission = permission.to_string(),
            company_id = company,
            plant_id = plant
        )
        .await
        .unwrap();
    }

    async fn page(&self, user: &TestUser, uri: &str) -> String {
        let res = self.app.get(uri).as_user(user).send().await;
        assert_eq!(res.status, 200, "GET {uri}: {}", res.body);
        res.body
    }

    async fn status(&self, user: &TestUser, uri: &str) -> u16 {
        self.app.get(uri).as_user(user).send().await.status
    }

    async fn invoice(&self, id: i64) -> GrInvoice {
        GrInvoice::fetch(&self.app.db, id).await.unwrap().unwrap()
    }
}

#[actix_web::test]
async fn reads_show_only_what_the_grants_reach() {
    let f = fixture().await;
    let anna = f
        .staff(
            "anna@grants.test",
            &[("gr_invoices.read", At::Company(f.company_a))],
        )
        .await;

    let list = f.page(&anna, "/admin/gr_invoices").await;
    assert!(list.contains("Invoice Alpha"), "{list}");
    assert!(!list.contains("Invoice Beta"), "{list}");
    assert!(list.contains("NAV gr_invoices;"), "{list}");
    assert!(!list.contains("NAV gr_stocks;"), "{list}");
    assert_eq!(
        f.status(&anna, &format!("/admin/gr_invoices/{}", f.invoice_b))
            .await,
        404
    );
    // The JSON API too.
    let api = f
        .app
        .get("/api/gr_invoices")
        .as_user(&anna)
        .send()
        .await
        .json();
    let titles: Vec<&str> = api["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Invoice Alpha"], "{api}");
    // Without the permission anywhere: no page at all.
    assert_eq!(f.status(&anna, "/admin/gr_stocks").await, 404);

    // A plain page's sidebar shows the granted sections.
    let page = f.page(&anna, "/probe/page").await;
    assert!(page.contains("NAV gr_invoices;"), "{page}");

    // A role that holds the permission itself reads everywhere.
    let auditor = f.app.user("audit@grants.test", AppRole::Auditor).await;
    let list = f.page(&auditor, "/admin/gr_invoices").await;
    assert!(
        list.contains("Invoice Alpha") && list.contains("Invoice Beta"),
        "{list}"
    );
}

#[actix_web::test]
async fn a_company_reaches_its_plants_and_a_plant_only_itself() {
    let f = fixture().await;
    let company = f
        .staff(
            "company@grants.test",
            &[
                ("gr_stocks.read", At::Company(f.company_a)),
                ("gr_plants.read", At::Company(f.company_a)),
            ],
        )
        .await;
    let list = f.page(&company, "/admin/gr_stocks").await;
    assert!(
        list.contains("Bolts A1") && list.contains("Nuts A2"),
        "{list}"
    );
    assert!(!list.contains("Gears B1"), "{list}");
    let plants = f.page(&company, "/admin/gr_plants").await;
    assert!(
        plants.contains("Alpha North") && plants.contains("Alpha South"),
        "{plants}"
    );
    assert!(!plants.contains("Beta West"), "{plants}");
    let ids = f.page(&company, "/probe/allowed").await;
    assert_eq!(ids, format!("Some([{}, {}])", f.plant_a1, f.plant_a2));

    let plant = f
        .staff(
            "plant@grants.test",
            &[
                ("gr_stocks.read", At::Plant(f.plant_a1)),
                ("gr_invoices.read", At::Plant(f.plant_a1)),
                ("gr_companies.read", At::Plant(f.plant_a1)),
            ],
        )
        .await;
    let list = f.page(&plant, "/admin/gr_stocks").await;
    assert!(list.contains("Bolts A1"), "{list}");
    assert!(
        !list.contains("Nuts A2") && !list.contains("Gears B1"),
        "{list}"
    );
    // A plant grant never reaches its company's own rows.
    let invoices = f.page(&plant, "/admin/gr_invoices").await;
    assert!(!invoices.contains("Invoice"), "{invoices}");
    let companies = f.page(&plant, "/admin/gr_companies").await;
    assert!(!companies.contains("Alpha"), "{companies}");

    let everywhere = f
        .staff(
            "everywhere@grants.test",
            &[("gr_stocks.read", At::Everywhere)],
        )
        .await;
    let list = f.page(&everywhere, "/admin/gr_stocks").await;
    assert!(
        list.contains("Bolts A1") && list.contains("Gears B1"),
        "{list}"
    );
    assert_eq!(f.page(&everywhere, "/probe/allowed").await, "None");
}

#[actix_web::test]
async fn writing_needs_the_write_grant_to_reach_the_row() {
    let f = fixture().await;
    let ben = f
        .staff(
            "ben@grants.test",
            &[
                ("gr_invoices.read", At::Everywhere),
                ("gr_invoices.write", At::Company(f.company_a)),
            ],
        )
        .await;

    // B's invoice: visible, but read-only, with no actions.
    let form = f
        .page(&ben, &format!("/admin/gr_invoices/{}", f.invoice_b))
        .await;
    assert!(
        form.contains("can_edit=false can_delete=false actions= "),
        "{form}"
    );
    let list = f.page(&ben, "/admin/gr_invoices").await;
    assert!(list.contains("Invoice Alpha[approve]"), "{list}");
    assert!(list.contains("Invoice Beta[];"), "{list}");

    // Changing it is refused on every path.
    let b = f.invoice_b;
    let res = f
        .app
        .post(&format!("/admin/gr_invoices/{b}"))
        .as_user(&ben)
        .form(&[
            ("company_id", &f.company_b.to_string()),
            ("title", "Changed"),
        ])
        .send()
        .await;
    assert_eq!(res.status, 404, "{}", res.body);
    let res = f
        .app
        .post(&format!("/admin/gr_invoices/{b}/actions/approve"))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.status, 404);
    let res = f
        .app
        .delete(&format!("/admin/gr_invoices/{b}"))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.status, 404);
    let stored = f.invoice(b).await;
    assert_eq!(stored.title, "Invoice Beta");
    assert!(!stored.approved);

    // A's invoice: editable, its action runs.
    let a = f.invoice_a;
    let form = f.page(&ben, &format!("/admin/gr_invoices/{a}")).await;
    assert!(
        form.contains("can_edit=true can_delete=true actions=approve"),
        "{form}"
    );
    let res = f
        .app
        .post(&format!("/admin/gr_invoices/{a}/actions/approve"))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
    assert!(f.invoice(a).await.approved);

    // A hand-written delete follows the same reach.
    let res = f
        .app
        .post(&format!("/probe/delete/{b}"))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.body, "Err(NoAuth)");
    let res = f
        .app
        .post(&format!("/probe/delete/{a}"))
        .as_user(&ben)
        .send()
        .await;
    assert_eq!(res.body, "Ok(())");
    let perm = f.page(&ben, "/probe/perm").await;
    assert_eq!(perm, "read=true write=true");
}

#[actix_web::test]
async fn new_and_moved_rows_must_land_inside_the_write_reach() {
    let f = fixture().await;
    // No read permission on companies at all: the dropdown still offers
    // exactly the companies the invoice may be filed under.
    let cleo = f
        .staff(
            "cleo@grants.test",
            &[
                ("gr_invoices.read", At::Everywhere),
                ("gr_invoices.write", At::Company(f.company_a)),
            ],
        )
        .await;
    let form = f.page(&cleo, "/admin/gr_invoices/create").await;
    assert!(form.contains("OPTS company_id:Alpha,;"), "{form}");

    let res = f
        .app
        .post("/admin/gr_invoices/create")
        .as_user(&cleo)
        .form(&[
            ("company_id", &f.company_b.to_string()),
            ("title", "Sneaky"),
        ])
        .send()
        .await;
    assert_eq!(res.status, 200);
    assert!(
        res.body.contains("company_id=invalid_option;"),
        "{}",
        res.body
    );
    let res = f
        .app
        .post("/admin/gr_invoices/create")
        .as_user(&cleo)
        .form(&[("company_id", &f.company_a.to_string()), ("title", "Fine")])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);

    // Moving A's invoice to B: refused.
    let res = f
        .app
        .post(&format!("/admin/gr_invoices/{}", f.invoice_a))
        .as_user(&cleo)
        .form(&[("company_id", &f.company_b.to_string()), ("title", "Moved")])
        .send()
        .await;
    assert_eq!(res.status, 200);
    assert!(
        res.body.contains("company_id=invalid_option;"),
        "{}",
        res.body
    );
    assert_eq!(f.invoice(f.invoice_a).await.company_id, f.company_a);

    // Nowhere to file one: no create button, no create.
    let dora = f
        .staff("dora@grants.test", &[("gr_invoices.read", At::Everywhere)])
        .await;
    let list = f.page(&dora, "/admin/gr_invoices").await;
    assert!(list.contains("create=false"), "{list}");
}

#[actix_web::test]
async fn nested_rows_follow_their_parents_write_reach() {
    let f = fixture().await;
    let eve = f
        .staff(
            "eve@grants.test",
            &[
                ("gr_invoices.read", At::Everywhere),
                ("gr_invoices.write", At::Company(f.company_a)),
            ],
        )
        .await;
    let line = |invoice: i64| format!("/admin/gr_invoices/{invoice}/gr_lines/create");
    let res = f
        .app
        .post(&line(f.invoice_a))
        .as_user(&eve)
        .form(&[("text", "Line")])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    let res = f
        .app
        .post(&line(f.invoice_b))
        .as_user(&eve)
        .form(&[("text", "Line")])
        .send()
        .await;
    assert_eq!(res.status, 404, "{}", res.body);
    let list = f
        .page(
            &eve,
            &format!("/admin/gr_invoices/{}/gr_lines", f.invoice_b),
        )
        .await;
    assert!(list.contains("create=false"), "{list}");

    // Links change the owner row: its write reach counts.
    let eve = f
        .staff(
            "eve2@grants.test",
            &[
                ("gr_invoices.read", At::Everywhere),
                ("gr_invoices.write", At::Company(f.company_a)),
                ("gr_partners.read", At::Everywhere),
            ],
        )
        .await;
    let link = |invoice: i64| format!("/admin/gr_invoices/{invoice}/gr_invoice_partners");
    let partner = f.partner.to_string();
    let res = f
        .app
        .post(&link(f.invoice_b))
        .as_user(&eve)
        .form(&[("id", &partner)])
        .send()
        .await;
    assert_eq!(res.status, 404, "{}", res.body);
    let res = f
        .app
        .post(&link(f.invoice_a))
        .as_user(&eve)
        .form(&[("id", &partner)])
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
}

#[actix_web::test]
async fn scope_rows_are_reached_by_their_own_grants() {
    let f = fixture().await;
    let finn = f
        .staff(
            "finn@grants.test",
            &[
                ("gr_companies.read", At::Company(f.company_a)),
                ("gr_companies.write", At::Company(f.company_a)),
                ("gr_plants.read", At::Company(f.company_a)),
                ("gr_plants.write", At::Company(f.company_a)),
            ],
        )
        .await;
    let list = f.page(&finn, "/admin/gr_companies").await;
    assert!(list.contains("Alpha;") && !list.contains("Beta"), "{list}");
    // A new company is everyone's business: a company grant can't create one.
    assert!(list.contains("create=false"), "{list}");
    let res = f
        .app
        .post("/admin/gr_companies/create")
        .as_user(&finn)
        .form(&[("name", "Gamma")])
        .send()
        .await;
    assert_eq!(res.status, 404);
    let form = f
        .page(&finn, &format!("/admin/gr_companies/{}", f.company_a))
        .await;
    assert!(form.contains("can_edit=true"), "{form}");

    // A plant goes under a company the plant grant reaches…
    let res = f
        .app
        .post("/admin/gr_plants/create")
        .as_user(&finn)
        .form(&[
            ("company_id", &f.company_b.to_string()),
            ("name", "Beta East"),
        ])
        .send()
        .await;
    assert!(
        res.body.contains("company_id=invalid_option;"),
        "{}",
        res.body
    );
    let res = f
        .app
        .post("/admin/gr_plants/create")
        .as_user(&finn)
        .form(&[
            ("company_id", &f.company_a.to_string()),
            ("name", "Alpha East"),
        ])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);

    // …and stays there: the company is create_only, shown but not sent.
    let a1 = f.plant_a1;
    let form = f.page(&finn, &format!("/admin/gr_plants/{a1}")).await;
    assert!(form.contains("OPTS company_id:Alpha,;"), "{form}");
    let res = f
        .app
        .post(&format!("/admin/gr_plants/{a1}"))
        .as_user(&finn)
        .form(&[
            ("company_id", &f.company_b.to_string()),
            ("name", "Renamed"),
        ])
        .send()
        .await;
    assert_eq!(res.status, 302, "{}", res.body);
    let stored = GrPlant::fetch(&f.app.db, a1).await.unwrap().unwrap();
    assert_eq!(
        (stored.company_id, stored.name.as_str()),
        (f.company_a, "Renamed")
    );

    // A plant grant writes that plant, not its siblings.
    let gus = f
        .staff(
            "gus@grants.test",
            &[
                ("gr_plants.read", At::Company(f.company_a)),
                ("gr_plants.write", At::Plant(f.plant_a2)),
            ],
        )
        .await;
    let form = f
        .page(&gus, &format!("/admin/gr_plants/{}", f.plant_a2))
        .await;
    assert!(form.contains("can_edit=true"), "{form}");
    let form = f.page(&gus, &format!("/admin/gr_plants/{a1}")).await;
    assert!(form.contains("can_edit=false"), "{form}");
    assert_eq!(
        f.status(&gus, &format!("/admin/gr_plants/{}", f.plant_b1))
            .await,
        404
    );
}

#[actix_web::test]
async fn shared_rows_are_reached_from_anywhere() {
    let f = fixture().await;
    let hana = f
        .staff(
            "hana@grants.test",
            &[("gr_partners.read", At::Plant(f.plant_b1))],
        )
        .await;
    let list = f.page(&hana, "/admin/gr_partners").await;
    assert!(list.contains("Partner Pat"), "{list}");
}

#[actix_web::test]
async fn data_never_grants_user_admin_settings_or_admin_only_models() {
    let f = fixture().await;
    let ivo = f
        .staff(
            "ivo@grants.test",
            &[
                ("users.read", At::Everywhere),
                ("users.write", At::Everywhere),
                ("admin_settings.write", At::Everywhere),
                ("gr_secrets.read", At::Everywhere),
                ("gr_grants.write", At::Everywhere),
                ("all", At::Everywhere),
            ],
        )
        .await;
    assert_eq!(f.status(&ivo, "/admin/gr_secrets").await, 404);
    assert_eq!(f.status(&ivo, "/admin/gr_grants").await, 404);
    assert_eq!(f.status(&ivo, "/admin/gr_invoices").await, 404);

    // A wildcard is a grant like any other.
    let jo = f
        .staff(
            "jo@grants.test",
            &[("gr_invoices.*", At::Company(f.company_a))],
        )
        .await;
    let form = f
        .page(&jo, &format!("/admin/gr_invoices/{}", f.invoice_a))
        .await;
    assert!(form.contains("can_edit=true"), "{form}");
    assert_eq!(
        f.status(&jo, &format!("/admin/gr_invoices/{}", f.invoice_b))
            .await,
        404
    );
}

#[actix_web::test]
async fn a_revoked_grant_stops_on_the_next_request() {
    let f = fixture().await;
    let kai = f
        .staff("kai@grants.test", &[("gr_invoices.read", At::Everywhere)])
        .await;
    assert_eq!(f.status(&kai, "/admin/gr_invoices").await, 200);
    sqlx::query("DELETE FROM gr_grants WHERE user_id = ?")
        .bind(kai.id)
        .execute(&f.app.db)
        .await
        .unwrap();
    assert_eq!(f.status(&kai, "/admin/gr_invoices").await, 404);
}

#[actix_web::test]
async fn the_loader_runs_once_per_request_and_never_for_admins() {
    let f = fixture().await;
    let lea = f
        .staff("lea@grants.test", &[("gr_invoices.read", At::Everywhere)])
        .await;
    let before = loads(lea.id);
    // The extractor, the generated handler and the page's sidebar share one.
    f.page(&lea, "/admin/gr_invoices").await;
    assert_eq!(loads(lea.id), before + 1);

    let boss = f.app.user("boss@grants.test", AppRole::Boss).await;
    let list = f.page(&boss, "/admin/gr_invoices").await;
    assert!(list.contains("Invoice Beta"), "{list}");
    assert_eq!(loads(boss.id), 0);
    let locked = f.app.user("locked@grants.test", AppRole::Locked).await;
    f.grant(&locked, "gr_invoices.read", &At::Everywhere).await;
    assert_eq!(f.status(&locked, "/admin/gr_invoices").await, 404);
    assert_eq!(loads(locked.id), 0);
}

#[actix_web::test]
async fn a_grants_loader_needs_the_role_type() {
    let Err(problem) = TestApp::try_new(FrameworkApp::new().theme(theme()).grants(load)).await
    else {
        panic!("must not boot");
    };
    assert!(
        problem.contains("FrameworkApp::grants needs the app's role type"),
        "{problem}"
    );
}

#[actix_web::test]
async fn without_a_loader_a_role_without_permissions_gets_nothing() {
    let f = fixture_with(false).await;
    let max = f
        .staff("max@grants.test", &[("gr_invoices.read", At::Everywhere)])
        .await;
    assert_eq!(f.status(&max, "/admin/gr_invoices").await, 404);
    assert_eq!(loads(max.id), 0);
}

#[actix_web::test]
async fn related_panels_show_only_reached_rows() {
    let f = fixture().await;
    let nia = f
        .staff(
            "nia@grants.test",
            &[
                ("gr_companies.read", At::Everywhere),
                ("gr_invoices.read", At::Company(f.company_b)),
            ],
        )
        .await;
    let form = f
        .page(&nia, &format!("/admin/gr_companies/{}", f.company_a))
        .await;
    assert!(!form.contains("REL gr_invoices"), "{form}");
    let form = f
        .page(&nia, &format!("/admin/gr_companies/{}", f.company_b))
        .await;
    assert!(form.contains("REL gr_invoices=1;"), "{form}");
}

#[actix_web::test]
async fn the_catalog_lists_what_data_may_grant() {
    let f = fixture().await;
    let boss = f.app.user("cat@grants.test", AppRole::Boss).await;
    let groups = f
        .app
        .get("/probe/catalog")
        .as_user(&boss)
        .send()
        .await
        .json();
    let group = |base: &str| {
        groups
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["base"] == base)
            .cloned()
    };
    let invoices = group("gr_invoices").unwrap();
    assert_eq!(
        invoices["permissions"],
        json!([
            "gr_invoices.read",
            "gr_invoices.write",
            "gr_invoices.export"
        ])
    );
    assert_eq!(invoices["scopes"], json!(["gr_companies"]));
    assert_eq!(group("gr_stocks").unwrap()["scopes"], json!(["gr_plants"]));
    assert_eq!(group("gr_plants").unwrap()["scopes"], json!(["gr_plants"]));
    assert_eq!(group("gr_partners").unwrap()["scopes"], json!([]));
    assert_eq!(
        group("gr_reports").unwrap()["permissions"],
        json!(["gr_reports.export"])
    );
    for absent in [
        "gr_secrets",
        "gr_grants",
        "users",
        "admin_settings",
        "gr_lines",
    ] {
        assert!(group(absent).is_none(), "{absent}: {groups}");
    }
}

#[actix_web::test]
async fn deleting_a_row_still_pointed_at_is_a_conflict() {
    let f = fixture().await;
    let boss = f.app.user("del@grants.test", AppRole::Boss).await;
    let a = f.company_a;
    let res = f
        .app
        .delete(&format!("/admin/gr_companies/{a}"))
        .as_user(&boss)
        .send()
        .await;
    assert_eq!(res.status, 409, "{}", res.body);
    let body = res.json();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "still_referenced");
    assert!(
        body["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{body}"
    );
    let res = f
        .app
        .post(&format!("/admin/gr_companies/{a}/delete"))
        .as_user(&boss)
        .send()
        .await;
    assert_eq!(res.status, 409);
    assert!(
        res.body.contains("GENERAL still_referenced;"),
        "{}",
        res.body
    );
    assert!(GrCompany::fetch(&f.app.db, a).await.unwrap().is_some());

    // Nothing points at it: gone.
    let lonely = insert!(GrCompany, &f.app.db, name = "Lonely".to_string())
        .await
        .unwrap()
        .id;
    let res = f
        .app
        .delete(&format!("/admin/gr_companies/{lonely}"))
        .as_user(&boss)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let _ = (f.plant_a2, f.plant_b1);
}
