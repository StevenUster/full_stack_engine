//! Maintenance mode and the admin settings page, driven through the
//! production stack (`TestApp`): who may switch it, what visitors get while
//! it is on (a 503 page, writes refused), what stays open (sign-in, health
//! checks, API reads, assets) and that admins keep the whole app, with the
//! banner flag in their pages' context.

#![deny(warnings)]

use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::prelude::RenderTplExt;
use full_stack_engine::testing::{TestApp, TestCall, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Admin, "admin", ["all"]),
    (Operator, "operator", ["admin_settings.read"]),
    (Member, "member", []),
    (None, "none", ["none"]),
}

fn theme() -> Theme {
    Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap())
        .with_file("maintenance.html", "MAINTENANCE")
        .with_file(
            "admin/settings.html",
            "settings on={{ maintenance_enabled }} write={{ can_write }}",
        )
        .with_file(
            "page.html",
            "page banner={{ maintenance_mode | default(value=false) }}",
        )
        .with_file("_astro/app.css", "body{}")
}

fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/page",
        web::get().to(|req: HttpRequest| async move { req.render_tpl("page", &json!({})).await }),
    );
    cfg.route(
        "/notes",
        web::post().to(|data: web::Data<full_stack_engine::AppData>| async move {
            sqlx::query("INSERT INTO notes (text) VALUES ('written')")
                .execute(&data.db)
                .await
                .unwrap();
            HttpResponse::Ok().body("saved")
        }),
    );
    cfg.route("/login", web::get().to(|| async { "login form" }));
    cfg.route("/login", web::post().to(|| async { "signed in" }));
    cfg.route("/api/items", web::get().to(|| async { "[]" }));
    cfg.route("/api/items", web::post().to(|| async { "created" }));
}

async fn test_app() -> TestApp {
    let app = TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(routes)
            .models::<AppRole>(),
    )
    .await;
    for ddl in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL)",
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL)",
    ] {
        sqlx::query(ddl).execute(&app.db).await.unwrap();
    }
    app
}

async fn switch(app: &TestApp, user: &TestUser, enabled: &str) -> u16 {
    app.post("/admin/settings/maintenance")
        .as_user(user)
        .form(&[("enabled", enabled)])
        .send()
        .await
        .status
}

fn signed<'a>(user: Option<&TestUser>, req: TestCall<'a>) -> TestCall<'a> {
    match user {
        Some(user) => req.as_user(user),
        None => req,
    }
}

async fn notes(app: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM notes")
        .fetch_one(&app.db)
        .await
        .unwrap()
}

#[actix_web::test]
async fn only_admin_settings_writers_switch_it() {
    let app = test_app().await;
    let admin = app.user("admin@test.dev", AppRole::Admin).await;
    let operator = app.user("operator@test.dev", AppRole::Operator).await;
    let member = app.user("member@test.dev", AppRole::Member).await;

    let res = app.get("/admin/settings").as_user(&admin).send().await;
    assert_eq!(res.body, "settings on=false write=true");
    let res = app.get("/admin/settings").as_user(&operator).send().await;
    assert_eq!(res.body, "settings on=false write=false");
    // Denied is a 404, as everywhere; signed out is the login page.
    let res = app.get("/admin/settings").as_user(&member).send().await;
    assert_eq!(res.status, 404);
    let res = app.get("/admin/settings").send().await;
    assert_eq!(res.status, 302);

    assert_eq!(switch(&app, &operator, "1").await, 404);
    assert_eq!(switch(&app, &member, "1").await, 404);
    assert_eq!(switch(&app, &admin, "yes").await, 400);
    assert_eq!(app.get("/page").send().await.status, 200);

    let res = app
        .post("/admin/settings/maintenance")
        .as_user(&admin)
        .form(&[("enabled", "1")])
        .send()
        .await;
    assert_eq!(res.status, 303);
    assert_eq!(res.location(), Some("/admin/settings"));
    let res = app.get("/admin/settings").as_user(&admin).send().await;
    assert_eq!(res.body, "settings on=true write=true");
    let stored: String =
        sqlx::query_scalar("SELECT value FROM fse_settings WHERE key = 'maintenance_mode'")
            .fetch_one(&app.db)
            .await
            .unwrap();
    assert_eq!(stored, "on");

    assert_eq!(switch(&app, &admin, "0").await, 303);
    assert_eq!(app.get("/page").send().await.status, 200);
}

#[actix_web::test]
async fn visitors_get_the_maintenance_page_and_cannot_write() {
    let app = test_app().await;
    let admin = app.user("admin@test.dev", AppRole::Admin).await;
    let member = app.user("member@test.dev", AppRole::Member).await;
    assert_eq!(switch(&app, &admin, "1").await, 303);

    for user in [None, Some(&member)] {
        let res = signed(user, app.get("/page")).send().await;
        assert_eq!(res.status, 503);
        assert_eq!(res.body, "MAINTENANCE");
        assert_eq!(res.headers.get("retry-after").unwrap(), "120");
        assert_eq!(res.headers.get("cache-control").unwrap(), "no-store");

        let res = signed(user, app.post("/notes")).send().await;
        assert_eq!(res.status, 503);
        let res = signed(user, app.post("/api/items")).send().await;
        assert_eq!(res.status, 503);
        // Not even a reader of the page may switch it off.
        assert_eq!(switch(&app, &member, "0").await, 503);
    }
    assert_eq!(notes(&app).await, 0);
}

#[actix_web::test]
async fn sign_in_health_api_reads_and_assets_stay_open() {
    let app = test_app().await;
    let admin = app.user("admin@test.dev", AppRole::Admin).await;
    assert_eq!(switch(&app, &admin, "1").await, 303);

    assert_eq!(app.get("/login").send().await.body, "login form");
    assert_eq!(app.post("/login").send().await.body, "signed in");
    assert_eq!(app.get("/healthz").send().await.status, 200);
    assert_eq!(app.get("/readyz").send().await.status, 200);
    assert_eq!(app.get("/api/items").send().await.body, "[]");
    assert_eq!(app.get("/_astro/app.css").send().await.status, 200);
    // Everything else stays closed.
    assert_eq!(app.get("/page").send().await.status, 503);
    assert_eq!(app.get("/uploads/missing.png").send().await.status, 404);
}

#[actix_web::test]
async fn admins_keep_the_whole_app_with_the_banner_flag() {
    let app = test_app().await;
    let admin = app.user("admin@test.dev", AppRole::Admin).await;

    let res = app.get("/page").as_user(&admin).send().await;
    assert_eq!(res.body, "page banner=false");

    assert_eq!(switch(&app, &admin, "1").await, 303);
    let res = app.get("/page").as_user(&admin).send().await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body, "page banner=true");
    let res = app.post("/notes").as_user(&admin).send().await;
    assert_eq!(res.body, "saved");
    assert_eq!(notes(&app).await, 1);
}

#[actix_web::test]
async fn the_command_switches_it_for_the_running_app() {
    let app = test_app().await;
    app.run_command("maintenance", &["on"]).await.unwrap();
    assert_eq!(app.get("/page").send().await.status, 503);
    app.run_command("maintenance", &["status"]).await.unwrap();
    assert!(app.run_command("maintenance", &["maybe"]).await.is_err());
}
