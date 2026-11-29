//! Tenancy over the production stack: a portal on `localhost`, tenants on
//! `<slug>.localhost`, one database each. What one tenant can't see or do in
//! another, how a portal login reaches a tenant (and can't be replayed or
//! stolen), signup, invitations, members, maintenance and the closed
//! `AppData::db`.
//!
//! The roles have no `admin`/`user` names on purpose: the portal's
//! `DefaultRole` has those, and a token read with the wrong role type would
//! otherwise still parse.

#![deny(warnings)]

use actix_web::http::header::SET_COOKIE;
use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::prelude::{RenderTplExt as _, model};
use full_stack_engine::tenancy::RequestDb as _;
use full_stack_engine::tenancy::Tenancy;
use full_stack_engine::testing::{TestApp, TestResponse, TestTenant, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{AppData, FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Owner, "owner", ["all"]),
    (Manager, "manager", ["users.read", "users.write", "tenant_notes.read", "tenant_notes.write"]),
    (Clerk, "clerk", ["tenant_notes.read", "tenant_notes.write"]),
    (Nobody, "nobody", ["none"]),
}

/// A note belongs to the member who wrote it.
#[model(owner = user_id)]
pub struct TenantNote {
    pub id: i64,
    pub user_id: i64,
    #[ui(list)]
    pub title: String,
}

fn theme() -> Theme {
    let mut theme = Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap());
    for (name, body) in [
        ("login", "LOGIN"),
        ("register", "REGISTER"),
        ("register-success", "REGISTERED"),
        ("forgot-password", "FORGOT"),
        ("reset-password", "RESET"),
        ("settings", "SETTINGS error={{ error | default(value='') }}"),
        ("admin/settings", "ADMIN SETTINGS"),
        ("maintenance", "MAINTENANCE"),
        ("error", "ERROR {{ status }}"),
        ("public/error", "PUBLIC ERROR {{ status }}"),
        (
            "portal",
            "PORTAL {% for t in tenants %}TENANT {{ t.slug }} {{ t.url }};{% endfor %}\
             {% for i in invites %}INVITE {{ i.id }} {{ i.tenant_name }} {{ i.role }};{% endfor %}\
             create={{ can_create }} error={{ error | default(value='') }}",
        ),
        (
            "portal/new-tenant",
            "NEW TENANT error={{ error | default(value='') }} domain={{ domain }}",
        ),
        (
            "users",
            "USERS {% for r in rows %}{{ r.email }}|{{ r.role }};{% endfor %}\
             invite={{ can_invite | default(value=false) }} ok={{ invite_success | default(value='') }}\
             {% for i in invites | default(value=[]) %} PENDING {{ i.email }}{% endfor %}",
        ),
        ("user", "USER {{ email }}"),
        (
            "fse/list",
            "LIST {% for r in rows %}{{ r.title }};{% endfor %}",
        ),
        ("fse/form", "FORM"),
        (
            "emails/tenant-invite",
            "INVITE {{ tenant_name }} {{ portal_url }}",
        ),
        (
            "probe",
            "{% if t.tenancy is defined %}tenancy-texts{% else %}no-tenancy-texts{% endif %}",
        ),
    ] {
        theme = theme.with_file(&format!("{name}.html"), body);
    }
    theme.with_file("_astro/app.css", "body{}")
}

fn routes(cfg: &mut web::ServiceConfig) {
    // The request's own database: the tenant's.
    cfg.route(
        "/count",
        web::get().to(|req: HttpRequest| async move {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tenant_notes")
                .fetch_one(&req.db())
                .await
                .unwrap();
            HttpResponse::Ok().body(n.to_string())
        }),
    );
    // What code that still uses `data.db` gets with tenancy.
    cfg.route(
        "/raw-count",
        web::get().to(|data: web::Data<AppData>| async move {
            match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tenant_notes")
                .fetch_one(&data.db)
                .await
            {
                Ok(n) => HttpResponse::Ok().body(n.to_string()),
                Err(_) => HttpResponse::Ok().body("closed"),
            }
        }),
    );
    cfg.route(
        "/raw-write",
        web::post().to(|data: web::Data<AppData>| async move {
            match sqlx::query("CREATE TABLE shared (x INTEGER)")
                .execute(&data.db)
                .await
            {
                Ok(_) => HttpResponse::Ok().body("created"),
                Err(_) => HttpResponse::Ok().body("refused"),
            }
        }),
    );
    cfg.route(
        "/probe",
        web::get().to(|req: HttpRequest| async move { req.render_tpl("probe", &json!({})).await }),
    );
}

fn framework_app(tenancy: Tenancy) -> FrameworkApp {
    FrameworkApp::new()
        .theme(theme())
        .configure(routes)
        .tenancy(tenancy)
        .models::<AppRole>()
        .migrator(sqlx::migrate!("./tests/fixtures/tenancy_migrations"))
}

async fn app() -> TestApp {
    TestApp::new(framework_app(Tenancy::subdomain::<AppRole>())).await
}

/// A `Set-Cookie` of `res` by name.
fn cookie(res: &TestResponse, name: &str) -> Option<String> {
    res.headers.get_all(SET_COOKIE).find_map(|value| {
        let value = value.to_str().ok()?;
        let (pair, _) = value.split_once(';').unwrap_or((value, ""));
        let (n, v) = pair.split_once('=')?;
        (n == name).then(|| v.to_string())
    })
}

async fn note(app: &TestApp, tenant: &TestTenant, user: &TestUser, title: &str) -> u16 {
    app.post("/admin/tenant_notes/create")
        .on(tenant)
        .as_user(user)
        .form(&[("title", title)])
        .send()
        .await
        .status
}

async fn notes(app: &TestApp, tenant: &TestTenant, user: &TestUser) -> TestResponse {
    app.get("/admin/tenant_notes")
        .on(tenant)
        .as_user(user)
        .send()
        .await
}

/// Signs `account` (a portal session) into `tenant` the way a browser does,
/// returning the tenant's session cookie value.
async fn sign_in(app: &TestApp, tenant: &TestTenant, account: &TestUser) -> Option<String> {
    let login = app.get("/login").on(tenant).send().await;
    assert_eq!(login.status, 303);
    let state = cookie(&login, "__Host-fse_handoff").expect("state cookie");
    let open_path = login
        .location()
        .unwrap()
        .strip_prefix("http://localhost")
        .expect("to the portal")
        .to_string();
    let open = app.get(&open_path).as_user(account).send().await;
    let handoff_path = open
        .location()?
        .strip_prefix(&format!("http://{}.localhost", tenant.slug))?
        .to_string();
    let handoff = app
        .get(&handoff_path)
        .on(tenant)
        .header("cookie", &format!("__Host-fse_handoff={state}"))
        .send()
        .await;
    cookie(&handoff, "__Host-token").filter(|v| !v.is_empty())
}

#[actix_web::test]
async fn hosts_route_to_the_portal_a_tenant_or_nowhere() {
    let app = app().await;
    let acme = app.tenant("acme").await;

    // The portal, signed out: its chooser wants a login.
    assert_eq!(app.get("/").send().await.location(), Some("/login"));
    assert!(app.get("/login").send().await.body.contains("LOGIN"));

    // A tenant: its generated pages exist (here: sign in first).
    let res = app.get("/admin/tenant_notes").on(&acme).send().await;
    assert_eq!(res.location(), Some("/login"));

    // An unknown tenant, a deeper subdomain, an IP: no such site.
    for host in ["nope.localhost", "a.acme.localhost", "127.0.0.1:8080"] {
        let res = app.get("/login").header("host", host).send().await;
        assert_eq!(res.status, 404, "{host}");
    }
    // The probes answer on any host.
    for host in ["127.0.0.1:8080", "nope.localhost", "acme.localhost"] {
        let res = app.get("/healthz").header("host", host).send().await;
        assert_eq!(res.status, 200, "{host}");
        let res = app.get("/readyz").header("host", host).send().await;
        assert_eq!(res.status, 200, "{host}");
    }
    // Theme assets on both.
    assert_eq!(app.get("/_astro/app.css").send().await.status, 200);
    assert_eq!(
        app.get("/_astro/app.css").on(&acme).send().await.status,
        200
    );

    // Each site only has its own pages.
    assert_eq!(app.get("/admin/tenant_notes").send().await.status, 404);
    let owner = app.member(&acme, "o@acme.test", AppRole::Owner).await;
    assert_eq!(
        app.get("/tenants/new")
            .on(&acme)
            .as_user(&owner)
            .send()
            .await
            .status,
        404
    );
}

#[actix_web::test]
async fn tenants_cannot_see_each_other() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let globex = app.tenant("globex").await;
    let anna = app.member(&acme, "anna@acme.test", AppRole::Clerk).await;
    let bob = app.member(&globex, "bob@globex.test", AppRole::Owner).await;

    assert_eq!(note(&app, &acme, &anna, "Acme secret").await, 302);
    assert!(notes(&app, &acme, &anna).await.body.contains("Acme secret"));
    // Globex has its own database: even its owner sees nothing of Acme's.
    assert!(
        !notes(&app, &globex, &bob)
            .await
            .body
            .contains("Acme secret")
    );
    let count = |t: &TestTenant, u: &TestUser| app.get("/count").on(t).as_user(u).send();
    assert_eq!(count(&acme, &anna).await.body, "1");
    assert_eq!(count(&globex, &bob).await.body, "0");

    // Anna's session is Acme's: refused on Globex and on the portal.
    let res = notes(&app, &globex, &anna).await;
    assert_eq!(res.location(), Some("/login"), "{}", res.body);
    assert_eq!(
        app.get("/").as_user(&anna).send().await.location(),
        Some("/login")
    );
    // A portal session is no tenant session either.
    let portal = app.account("anna@acme.test").await;
    assert_eq!(notes(&app, &acme, &portal).await.location(), Some("/login"));
}

#[actix_web::test]
async fn a_portal_login_reaches_a_tenant_once() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let member = app.member(&acme, "m@acme.test", AppRole::Clerk).await;
    let account = app.account("m@acme.test").await;

    let token = sign_in(&app, &acme, &account).await.expect("signed in");
    let res = app
        .get("/admin/tenant_notes")
        .on(&acme)
        .header("cookie", &format!("__Host-token={token}"))
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);

    // The ticket works once, for its browser only.
    let login = app.get("/login").on(&acme).send().await;
    let state = cookie(&login, "__Host-fse_handoff").unwrap();
    let open = app
        .get(
            login
                .location()
                .unwrap()
                .strip_prefix("http://localhost")
                .unwrap(),
        )
        .as_user(&account)
        .send()
        .await;
    let handoff = open
        .location()
        .unwrap()
        .strip_prefix("http://acme.localhost")
        .unwrap()
        .to_string();
    let other_browser = app
        .get(&handoff)
        .on(&acme)
        .header("cookie", "__Host-fse_handoff=someone-elses-state")
        .send()
        .await;
    assert_eq!(
        other_browser.location(),
        Some("http://localhost/?error=access_denied")
    );
    // ...and refused (consumed) even for the right browser afterwards.
    let replay = app
        .get(&handoff)
        .on(&acme)
        .header("cookie", &format!("__Host-fse_handoff={state}"))
        .send()
        .await;
    assert_eq!(
        replay.location(),
        Some("http://localhost/?error=access_denied")
    );

    // A ticket for one tenant is no ticket for another.
    let globex = app.tenant("globex").await;
    let res = app
        .get(&handoff.replace("acme", "globex"))
        .on(&globex)
        .header("cookie", &format!("__Host-fse_handoff={state}"))
        .send()
        .await;
    assert!(res.location().unwrap().ends_with("error=access_denied"));

    // Not a member: no ticket at all.
    let stranger = app.account("stranger@x.test").await;
    assert!(sign_in(&app, &acme, &stranger).await.is_none());
    // A member whose role is the no-access one is turned away at the door.
    app.member(&acme, "m@acme.test", AppRole::Nobody).await;
    assert!(sign_in(&app, &acme, &account).await.is_none());
    let _ = member;
}

#[actix_web::test]
async fn logging_out_of_the_portal_ends_every_tenant_session() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let globex = app.tenant("globex").await;
    let in_acme = app.member(&acme, "x@both.test", AppRole::Clerk).await;
    let in_globex = app.member(&globex, "x@both.test", AppRole::Clerk).await;
    assert_eq!(notes(&app, &acme, &in_acme).await.status, 200);
    assert_eq!(notes(&app, &globex, &in_globex).await.status, 200);

    let portal = app.account("x@both.test").await;
    let res = app.post("/logout").as_user(&portal).send().await;
    assert_eq!(res.location(), Some("/login"));

    assert_eq!(
        notes(&app, &acme, &in_acme).await.location(),
        Some("/login")
    );
    assert_eq!(
        notes(&app, &globex, &in_globex).await.location(),
        Some("/login")
    );
}

#[actix_web::test]
async fn a_tenant_logout_ends_its_session_then_the_portals() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let member = app.member(&acme, "m@acme.test", AppRole::Clerk).await;
    let res = app.post("/logout").on(&acme).as_user(&member).send().await;
    assert_eq!(res.status, 200);
    assert!(res.body.contains("http://localhost/logout"), "{}", res.body);
    assert_eq!(notes(&app, &acme, &member).await.location(), Some("/login"));
}

#[actix_web::test]
async fn signing_up_a_tenant() {
    let app = TestApp::new(framework_app(
        Tenancy::subdomain::<AppRole>().max_tenants_per_account(1),
    ))
    .await;
    let founder = app.account("founder@new.test").await;
    let create = |name: &str, slug: &str| {
        app.post("/tenants/new")
            .as_user(&founder)
            .form(&[("name", name), ("slug", slug)])
            .send()
    };

    for (slug, error) in [
        ("ab", "slug_invalid"),
        ("ac_me", "slug_invalid"),
        ("www", "slug_reserved"),
        ("xn--acme", "slug_reserved"),
    ] {
        let res = create("Acme GmbH", slug).await;
        assert!(
            res.body.contains(&format!("error={error}")),
            "{slug}: {}",
            res.body
        );
    }
    assert!(create("", "acme").await.body.contains("error=name_invalid"));

    let res = create("Acme GmbH", "acme").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert!(
        res.body.contains("http://acme.localhost/login"),
        "{}",
        res.body
    );

    // The founder is the new tenant's admin and lands in it.
    let portal = app.get("/").as_user(&founder).send().await;
    // Template output is autoescaped (`/` included).
    assert!(
        portal
            .body
            .contains("TENANT acme http:&#x2F;&#x2F;acme.localhost&#x2F;login"),
        "{}",
        portal.body
    );
    assert!(
        portal.body.contains("create=false"),
        "one tenant per account here"
    );
    assert!(
        create("Second", "second")
            .await
            .body
            .contains("error=tenant_limit")
    );

    let other = app.account("other@new.test").await;
    let res = app
        .post("/tenants/new")
        .as_user(&other)
        .form(&[("name", "Copycat"), ("slug", "acme")])
        .send()
        .await;
    assert!(res.body.contains("error=slug_taken"), "{}", res.body);

    let tenant = TestTenant {
        id: 0,
        slug: "acme".into(),
        db: app.db.clone(),
    };
    let token = sign_in(&app, &tenant, &founder)
        .await
        .expect("founder signs in");
    let res = app
        .get("/users")
        .on(&tenant)
        .header("cookie", &format!("__Host-token={token}"))
        .send()
        .await;
    assert!(res.body.contains("founder@new.test|owner"), "{}", res.body);
}

#[actix_web::test]
async fn invitations_are_accepted_by_the_verified_owner_of_the_address() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let manager = app.member(&acme, "boss@acme.test", AppRole::Manager).await;
    let invite = |email: &str, role: &str| {
        app.post("/users/invite")
            .on(&acme)
            .as_user(&manager)
            .form(&[("email", email), ("role", role)])
            .send()
    };

    assert_eq!(
        invite("Carol@Example.test", "clerk").await.location(),
        Some("/users?flash=invited")
    );
    let users = app
        .get("/users?flash=invited")
        .on(&acme)
        .as_user(&manager)
        .send()
        .await;
    assert!(users.body.contains("ok=Invitation sent."), "{}", users.body);
    assert!(
        users.body.contains("PENDING carol@example.test"),
        "{}",
        users.body
    );
    assert!(users.body.contains("invite=true"));

    // A role the manager doesn't hold is not theirs to hand out.
    assert_eq!(invite("dave@example.test", "owner").await.status, 404);
    assert_eq!(
        invite("not-an-email", "clerk").await.location(),
        Some("/users?flash=invalid_email")
    );
    assert_eq!(
        invite("eve@example.test", "nobody").await.location(),
        Some("/users?flash=invalid_role")
    );
    assert_eq!(
        invite("boss@acme.test", "clerk").await.location(),
        Some("/users?flash=already_member")
    );

    // An unverified account with the address sees nothing.
    let carol = app.account("carol@example.test").await;
    sqlx::query("UPDATE users SET is_verified = 0 WHERE id = ?")
        .bind(carol.id)
        .execute(&app.db)
        .await
        .unwrap();
    assert!(
        !app.get("/")
            .as_user(&carol)
            .send()
            .await
            .body
            .contains("INVITE")
    );

    // Verified, it accepts — and is a clerk of Acme.
    sqlx::query("UPDATE users SET is_verified = 1 WHERE id = ?")
        .bind(carol.id)
        .execute(&app.db)
        .await
        .unwrap();
    let portal = app.get("/").as_user(&carol).send().await;
    let id: String = portal
        .body
        .split("INVITE ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap()
        .to_string();
    assert!(portal.body.contains("acme clerk"), "{}", portal.body);
    let res = app
        .post(&format!("/invites/{id}/accept"))
        .as_user(&carol)
        .send()
        .await;
    assert!(
        res.body.contains("http://acme.localhost/login"),
        "{}",
        res.body
    );
    let token = sign_in(&app, &acme, &carol).await.expect("carol signs in");
    let res = app
        .get("/admin/tenant_notes")
        .on(&acme)
        .header("cookie", &format!("__Host-token={token}"))
        .send()
        .await;
    assert_eq!(res.status, 200);

    // Someone else can't accept an invitation to another address.
    invite("frank@example.test", "clerk").await;
    let mallory = app.account("mallory@example.test").await;
    let res = app
        .post(&format!(
            "/invites/{}/accept",
            id.parse::<i64>().unwrap() + 1
        ))
        .as_user(&mallory)
        .send()
        .await;
    assert_eq!(res.location(), Some("/"));
}

#[actix_web::test]
async fn removing_a_member_keeps_their_data_and_never_the_last_admin() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let owner = app.member(&acme, "owner@acme.test", AppRole::Owner).await;
    let clerk = app.member(&acme, "clerk@acme.test", AppRole::Clerk).await;
    assert_eq!(note(&app, &acme, &clerk, "Kept").await, 302);

    let res = app
        .delete(&format!("/users/{}", clerk.id))
        .on(&acme)
        .as_user(&owner)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(notes(&app, &acme, &clerk).await.location(), Some("/login"));
    let (role, email): (String, String) =
        sqlx::query_as("SELECT role, email FROM users WHERE id = ?")
            .bind(clerk.id)
            .fetch_one(&acme.db)
            .await
            .unwrap();
    assert_eq!(role, "nobody");
    assert!(email.ends_with(".invalid"), "{email}");
    assert!(notes(&app, &acme, &owner).await.body.contains("Kept"));

    // The only admin can't remove themself, nor delete their account.
    let res = app
        .delete(&format!("/users/{}", owner.id))
        .on(&acme)
        .as_user(&owner)
        .send()
        .await;
    assert_eq!(res.status, 400);
    let portal = app.account("owner@acme.test").await;
    let res = app
        .post("/settings/delete-account")
        .as_user(&portal)
        .send()
        .await;
    assert!(res.body.contains("only admin of a tenant"), "{}", res.body);
}

#[actix_web::test]
async fn maintenance_belongs_to_the_platform_operator() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let owner = app.member(&acme, "owner@acme.test", AppRole::Owner).await;
    let operator = app.operator("ops@platform.test").await;

    // A tenant's admin has no admin settings: nothing answers there.
    let res = app
        .post("/admin/settings/maintenance")
        .on(&acme)
        .as_user(&owner)
        .form(&[("enabled", "1")])
        .send()
        .await;
    assert!(matches!(res.status, 404 | 405), "{}", res.status);
    assert_eq!(notes(&app, &acme, &owner).await.status, 200);

    let res = app
        .post("/admin/settings/maintenance")
        .as_user(&operator)
        .form(&[("enabled", "1")])
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
    // Every tenant is down, its admins included; the operator is not.
    assert_eq!(notes(&app, &acme, &owner).await.status, 503);
    assert_eq!(
        app.get("/admin/settings")
            .as_user(&operator)
            .send()
            .await
            .status,
        200
    );
    let customer = app.account("c@x.test").await;
    assert_eq!(app.get("/").as_user(&customer).send().await.status, 503);
}

#[actix_web::test]
async fn cross_origin_writes_are_refused() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let clerk = app.member(&acme, "clerk@acme.test", AppRole::Clerk).await;
    let post = |site: &str| {
        app.post("/admin/tenant_notes/create")
            .on(&acme)
            .as_user(&clerk)
            .header("sec-fetch-site", site)
            .form(&[("title", "x")])
            .send()
    };
    // Another tenant's page is the same *site*, but not the same origin.
    assert_eq!(post("same-site").await.status, 404);
    assert_eq!(post("cross-site").await.status, 404);
    assert_eq!(post("same-origin").await.status, 302);
    let res = app
        .post("/admin/tenant_notes/create")
        .on(&acme)
        .as_user(&clerk)
        .header("origin", "http://globex.localhost")
        .form(&[("title", "x")])
        .send()
        .await;
    assert_eq!(res.status, 404);
}

#[actix_web::test]
async fn data_db_is_closed_with_tenancy() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let clerk = app.member(&acme, "clerk@acme.test", AppRole::Clerk).await;
    assert_eq!(note(&app, &acme, &clerk, "one").await, 302);
    let get = |path: &str| app.get(path).on(&acme).as_user(&clerk).send();
    assert_eq!(get("/count").await.body, "1");
    assert_eq!(get("/raw-count").await.body, "closed");
    let res = app
        .post("/raw-write")
        .on(&acme)
        .as_user(&clerk)
        .send()
        .await;
    assert_eq!(res.body, "refused");
}

#[actix_web::test]
async fn tenancy_texts_ship_only_with_tenancy() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    assert_eq!(
        app.get("/probe").on(&acme).send().await.body,
        "tenancy-texts"
    );

    let plain = TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(routes)
            .models::<AppRole>(),
    )
    .await;
    assert_eq!(plain.get("/probe").send().await.body, "no-tenancy-texts");
}

#[actix_web::test]
async fn an_app_with_tenancy_refuses_what_it_cannot_do_yet() {
    let with_auth = TestApp::try_new(
        framework_app(Tenancy::subdomain::<AppRole>())
            .module(full_stack_engine::auth_module::module::<AppRole>()),
    )
    .await;
    let err = with_auth.err().expect("refused");
    assert!(err.contains("auth_module"), "{err}");

    let with_startup = TestApp::try_new(
        framework_app(Tenancy::subdomain::<AppRole>())
            .on_startup(|_| async { Ok::<(), Box<dyn std::error::Error>>(()) }),
    )
    .await;
    assert!(with_startup.err().expect("refused").contains("on_startup"));
}

#[actix_web::test]
async fn new_tenants_get_the_apps_starter_data() {
    let app = TestApp::new(framework_app(Tenancy::subdomain::<AppRole>().on_provision(
        |cx| async move {
            if cx.name == "Broken" {
                return Err(full_stack_engine::error::AppError::Internal(
                    "no starter data".into(),
                ));
            }
            let bot: i64 = sqlx::query_scalar(
                "INSERT INTO users (email, password) VALUES (?, '!') RETURNING id",
            )
            .bind(format!("bot@{}.invalid", cx.slug))
            .fetch_one(&cx.db)
            .await?;
            sqlx::query("INSERT INTO tenant_notes (user_id, title) VALUES (?, ?)")
                .bind(bot)
                .bind(format!("Welcome to {} ({})", cx.name, cx.slug))
                .execute(&cx.db)
                .await?;
            Ok(())
        },
    )))
    .await;
    let count = async |slug: &str| {
        let tenant = TestTenant {
            id: 0,
            slug: slug.into(),
            db: app.db.clone(),
        };
        let res = app.get("/count").on(&tenant).send().await;
        (res.status, res.body)
    };

    // A test tenant gets it…
    let bare = app.tenant("bare").await;
    let title: String = sqlx::query_scalar("SELECT title FROM tenant_notes")
        .fetch_one(&bare.db)
        .await
        .unwrap();
    assert_eq!(title, "Welcome to bare (bare)");

    // …and so does one a customer signs up.
    let founder = app.account("starter@new.test").await;
    let signup = |name: &'static str, slug: &'static str| {
        app.post("/tenants/new")
            .as_user(&founder)
            .form(&[("name", name), ("slug", slug)])
            .send()
    };
    let res = signup("Acme GmbH", "acme").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(count("acme").await, (200, "1".to_string()));

    // A failing hook undoes the signup: no tenant, and the slug is free.
    let res = signup("Broken", "broken").await;
    assert_ne!(res.status, 200, "{}", res.body);
    assert_eq!(count("broken").await.0, 404);
    let portal = app.get("/").as_user(&founder).send().await;
    assert!(!portal.body.contains("TENANT broken"), "{}", portal.body);
    let res = signup("Fixed", "broken").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(count("broken").await, (200, "1".to_string()));
}
