//! End-to-end HTTP tests for the generated CRUD routes: this test crate
//! plays the role of an app — `#[model]` structs + `define_roles!` — and
//! drives the mounted routes with real requests: permissions, forms with
//! validation errors, redirects, public pages, the JSON API, template
//! override preference, and app-route shadowing.

#![allow(dead_code)]

use actix_web::cookie::Cookie;
use actix_web::http::header::LOCATION;
use actix_web::{App, HttpResponse, test, web};
use chrono::NaiveDateTime;
use fse_orm::DbEnum;
use full_stack_engine::auth::create_jwt;
use full_stack_engine::models;
use full_stack_engine::prelude::{Role, model, tera};
use full_stack_engine::structs::User;
use full_stack_engine::{AppData, Env, define_roles};
use sqlx::SqlitePool;

define_roles! {
    (Admin, "admin", ["all"]),
    (Editor, "editor", ["content.read", "content.write"]),
    (Viewer, "viewer", ["content.read"]),
    (None, "none", ["none"]),
}

#[derive(DbEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum PostStatus {
    Draft,
    Published,
}

#[model(permission = "content", public_read = slug, api)]
struct Post {
    id: i64,
    #[ui(list, search)]
    title: String,
    #[orm(unique)]
    #[ui(list)]
    slug: String,
    #[orm(default = "draft")]
    #[ui(list, filter)]
    status: PostStatus,
    #[orm(default = now)]
    created_at: NaiveDateTime,
}

/// The framework's auth layer (the `AuthUser` extractor and the auth
/// module) works against a `users` table with the contract columns, so the
/// "app" defines one. `disabled` — no generated CRUD for it here. This is
/// the single definition for the whole test suite (build.rs creates one
/// table per name across tests/).
#[model(disabled)]
#[orm(table = "users")]
struct AppUser {
    id: i64,
    #[orm(unique)]
    email: String,
    password: String,
    #[orm(default = "none")]
    role: String,
    first_name: Option<String>,
    last_name: Option<String>,
    #[orm(default = true)]
    is_verified: bool,
    verification_token: Option<String>,
    verification_token_expires_at: Option<NaiveDateTime>,
    reset_token: Option<String>,
    reset_token_expires_at: Option<NaiveDateTime>,
    pending_email: Option<String>,
    email_change_token: Option<String>,
    email_change_token_expires_at: Option<NaiveDateTime>,
    #[orm(default = 0)]
    sessions_valid_after: i64,
    #[orm(default = now)]
    created_at: NaiveDateTime,
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn test_tera() -> tera::Tera {
    let mut t = tera::Tera::default();
    t.autoescape_on(vec![""]);
    // Stand-ins for the theme's generic templates (phase 3) — they dump just
    // enough context to assert on.
    t.add_raw_template(
        "fse/list",
        "LIST {{ meta.table }} n={{ rows | length }} total={{ total }}",
    )
    .unwrap();
    t.add_raw_template(
        "fse/form",
        "FORM {{ meta.table }} errors={{ errors | length }} new={{ is_new }}",
    )
    .unwrap();
    t.add_raw_template("fse/public-list", "PUB {{ meta.table }} total={{ total }}")
        .unwrap();
    t.add_raw_template("fse/public-detail", "PUBDET {{ row.slug }}")
        .unwrap();
    // A model-specific template: must win over fse/public-list.
    t.add_raw_template("posts", "PUB-OVERRIDE total={{ total }}")
        .unwrap();
    t
}

fn app_data(db: SqlitePool) -> web::Data<AppData> {
    web::Data::new(AppData {
        tera: test_tera(),
        db,
        env: Env::Prod,
        domain: String::new(),
        protocol: String::new(),
        config: std::sync::Arc::new(full_stack_engine::testing::config(SECRET)),
        smtp_from: String::new(),
        email_verification_enabled: false,
        context_injector: None,
        locales: std::collections::HashMap::new(),
        locale_selector: full_stack_engine::i18n::LocaleSelector::default(),
        themes: std::sync::Arc::default(),
    })
}

async fn token(db: &SqlitePool, role: AppRole) -> Cookie<'static> {
    let email = format!("{}@test.dev", Role::as_str(&role));
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, password, sessions_valid_after) VALUES (?, 'x', 0) \
         ON CONFLICT(email) DO UPDATE SET password = 'x' RETURNING id",
    )
    .bind(&email)
    .fetch_one(db)
    .await
    .unwrap();
    let user = User::<AppRole> {
        id,
        email,
        password: String::new(),
        role,
        created_at: chrono::Utc::now().naive_utc(),
        is_verified: true,
        verification_token: None,
    };
    Cookie::new("token", create_jwt(&user, SECRET).unwrap())
}

#[actix_web::test]
async fn generated_crud_over_http() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    Post::delete_where().all_rows().execute(&db).await.unwrap();
    let editor = token(&db, AppRole::Editor).await;
    let viewer = token(&db, AppRole::Viewer).await;

    let app = test::init_service(
        App::new()
            .app_data(app_data(db.clone()))
            .configure(models::mount_all::<AppRole>),
    )
    .await;

    // No token: the admin UI redirects to login.
    let res = test::call_service(
        &app,
        test::TestRequest::get().uri("/admin/posts").to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 302);
    assert_eq!(res.headers().get(LOCATION).unwrap(), "/login");

    // Read permission suffices for the list.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/posts")
            .cookie(viewer.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 200);
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "LIST posts n=0 total=0");

    // ...but not for the create form.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/posts/create")
            .cookie(viewer.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);

    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/posts/create")
            .cookie(editor.clone())
            .to_request(),
    )
    .await;
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "FORM posts errors=0 new=true");

    // Invalid submit re-renders the form with the collected errors.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/admin/posts/create")
            .cookie(editor.clone())
            .set_form([("title", ""), ("slug", "first"), ("status", "draft")])
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 200);
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "FORM posts errors=1 new=true");

    // Valid submit redirects to the new row.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/admin/posts/create")
            .cookie(editor.clone())
            .set_form([("title", "First"), ("slug", "first"), ("status", "draft")])
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 302);
    let location = res
        .headers()
        .get(LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with("/admin/posts/"), "{location}");
    let id: i64 = location.rsplit('/').next().unwrap().parse().unwrap();

    // Edit form renders the row; unknown id is 404.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&location)
            .cookie(editor.clone())
            .to_request(),
    )
    .await;
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "FORM posts errors=0 new=false");
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/posts/999999")
            .cookie(editor.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 404);

    // Update publishes the post.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&location)
            .cookie(editor.clone())
            .set_form([
                ("title", "First!"),
                ("slug", "first"),
                ("status", "published"),
            ])
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 302);

    // Public pages need no auth; the model-specific "posts" template wins
    // over the generic fse/public-list.
    let res = test::call_service(&app, test::TestRequest::get().uri("/posts").to_request()).await;
    assert_eq!(res.status().as_u16(), 200);
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "PUB-OVERRIDE total=1");

    let res = test::call_service(
        &app,
        test::TestRequest::get().uri("/posts/first").to_request(),
    )
    .await;
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "PUBDET first");
    let res = test::call_service(
        &app,
        test::TestRequest::get().uri("/posts/nope").to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 404);

    // Public JSON API.
    let res = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/posts").to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 200);
    let json: serde_json::Value = test::read_body_json(res).await;
    assert_eq!(json["total"], 1);
    assert_eq!(json["rows"][0]["slug"], "first");
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/posts/first")
            .to_request(),
    )
    .await;
    let json: serde_json::Value = test::read_body_json(res).await;
    assert_eq!(json["title"], "First!");

    // Delete: viewer forbidden, editor succeeds, second delete is 404.
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&location)
            .cookie(viewer.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&location)
            .cookie(editor.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 200);
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&location)
            .cookie(editor.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 404);

    assert!(Post::fetch(&db, id).await.unwrap().is_none());
}

/// App routes registered before the generated ones win on path conflicts —
/// the backend override mechanism.
#[actix_web::test]
async fn app_route_shadows_generated_route() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    let app = test::init_service(
        App::new()
            .app_data(app_data(db))
            .configure(|cfg| {
                cfg.route(
                    "/posts",
                    web::get().to(|| async { HttpResponse::Ok().body("APP WINS") }),
                );
            })
            .configure(models::mount_all::<AppRole>),
    )
    .await;

    let res = test::call_service(&app, test::TestRequest::get().uri("/posts").to_request()).await;
    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();
    assert_eq!(body, "APP WINS");
}

#[actix_web::test]
async fn nav_context_lists_readable_models_for_the_signed_in_user() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    let viewer = token(&db, AppRole::Viewer).await;
    let nobody = token(&db, AppRole::None).await;
    let data = app_data(db);

    let nav_for = |cookie: Option<Cookie<'static>>| {
        let mut req = test::TestRequest::default().app_data(data.clone());
        if let Some(cookie) = cookie {
            req = req.cookie(cookie);
        }
        let req = req.to_http_request();
        let mut ctx = serde_json::json!({});
        data.inject_request_context(&req, &mut ctx);
        models::inject_nav::<AppRole>(&req, &mut ctx);
        ctx
    };

    // Signed out: an empty nav (always present for theme loops), no user.
    let ctx = nav_for(None);
    assert_eq!(ctx["nav"], serde_json::json!([]));
    assert!(ctx.get("user").is_none());

    // `content.read` shows the posts admin page; the disabled users model
    // never appears.
    let ctx = nav_for(Some(viewer));
    assert_eq!(
        ctx["nav"],
        serde_json::json!([{
            "table": "posts",
            "href": "/admin/posts",
            "label": "Posts",
            "icon": "table",
            "public": false,
            "krate": "full_stack_engine",
        }])
    );
    // Without modules, every entry is the app's own: one unlabelled group.
    assert_eq!(ctx["nav_groups"].as_array().unwrap().len(), 1);
    assert!(ctx["nav_groups"][0]["label"].is_null());
    assert_eq!(ctx["nav_groups"][0]["entries"], ctx["nav"]);
    assert_eq!(ctx["user"]["role"], "viewer");
    assert_eq!(ctx["user"]["can_read_users"], false);

    // Without the permission the link is hidden.
    let ctx = nav_for(Some(nobody));
    assert_eq!(ctx["nav"], serde_json::json!([]));
    assert_eq!(ctx["user"]["is_admin"], false);
}
