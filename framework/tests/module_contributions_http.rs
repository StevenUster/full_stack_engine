//! What a module contributes beyond routes and locales, driven through the
//! production stack (`TestApp`): the signed-in user without naming the
//! app's role type (`CurrentUser`), typed configuration from the app's
//! fse.toml, page contexts and context injectors (the app's keys win),
//! `OpenAPI` paths, commands (an app command shadows a module's), and the
//! boot checks for dependencies and configuration.

#![deny(warnings)]

use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::models::openapi::ApiDocs;
use full_stack_engine::models::{AppResult, CurrentUser};
use full_stack_engine::modules::{CommandCtx, ModuleDef};
use full_stack_engine::prelude::RenderTplExt;
use full_stack_engine::testing::TestApp;
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::{Value, json};

define_roles! {
    (Admin, "admin", ["all"]),
    (Clerk, "clerk", ["shop.sell"]),
    (None, "none", ["none"]),
}

#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ShopConfig {
    currency: String,
}

/// Written without the app's role type, like any module.
fn shop() -> ModuleDef {
    ModuleDef::new("shop")
        .config::<ShopConfig>()
        .permissions(["shop.sell"])
        .routes(|cfg| {
            cfg.route(
                "/shop/me",
                web::get().to(|user: CurrentUser| async move {
                    HttpResponse::Ok().body(format!(
                        "{} {}",
                        user.id(),
                        user.has_permission("shop.sell")
                    ))
                }),
            );
            cfg.route(
                "/shop/visitor",
                web::get().to(|user: Option<CurrentUser>| async move {
                    HttpResponse::Ok().body(if user.is_some() {
                        "member"
                    } else {
                        "anonymous"
                    })
                }),
            );
            cfg.route(
                "/shop/currency",
                web::get().to(|config: web::Data<ShopConfig>| async move {
                    HttpResponse::Ok().body(config.currency.clone())
                }),
            );
            cfg.route(
                "/shop/page",
                web::get().to(|req: HttpRequest| async move {
                    req.render_tpl("shop/page", &json!({})).await
                }),
            );
        })
        .page_context("shop/page", |_req| async {
            AppResult::Ok(json!({ "from_module": "module-context", "shared": "module" }))
        })
        .context_injector(|_req, ctx: &mut Value| {
            ctx["injected"] = json!("module");
            ctx["module_only"] = json!("yes");
        })
        .api_paths(json!({ "/api/shop": { "get": { "summary": "Shop items" } } }))
        .command("hello", "Says hello", |ctx| Box::pin(note(ctx, "module")))
        .command("note", "Writes its arguments and the currency", |ctx| {
            Box::pin(async move {
                let currency = ctx.config::<ShopConfig>().unwrap().currency.clone();
                let text = format!("{} {currency}", ctx.args.join(" "));
                note(ctx, &text).await
            })
        })
}

async fn note(ctx: CommandCtx, text: &str) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("INSERT INTO notes (text) VALUES (?)")
        .bind(text)
        .execute(ctx.db())
        .await?;
    Ok(())
}

fn theme() -> Theme {
    Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap()).with_file(
        "shop/page.html",
        "{{ from_module }}|{{ shared }}|{{ injected }}|{{ module_only }}",
    )
}

fn app(shop: ModuleDef) -> FrameworkApp {
    FrameworkApp::new()
        .theme(theme())
        .modules([shop])
        .models::<AppRole>()
        .page_context("shop/page", |_req| async {
            AppResult::Ok(json!({ "shared": "app" }))
        })
        .global_context_injector(|_req, ctx| ctx["injected"] = json!("app"))
        .api_docs(
            ApiDocs::new("Test", "1", "Test API")
                .paths(json!({ "/api/app": { "get": { "summary": "App items" } } })),
        )
        .command("hello", "The app's hello", |ctx| Box::pin(note(ctx, "app")))
}

async fn test_app() -> TestApp {
    let app = TestApp::new(app(shop().app_config("fse-shop", "currency = \"CHF\"\n"))).await;
    for ddl in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL)",
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL)",
    ] {
        sqlx::query(ddl).execute(&app.db).await.unwrap();
    }
    app
}

#[actix_web::test]
async fn module_routes_get_the_user_and_their_config() {
    let app = test_app().await;
    let clerk = app.user("clerk@test.dev", AppRole::Clerk).await;
    let nobody = app.user("none@test.dev", AppRole::None).await;

    let res = app.get("/shop/me").as_user(&clerk).send().await;
    assert_eq!(res.body, format!("{} true", clerk.id));
    let res = app.get("/shop/me").as_user(&nobody).send().await;
    assert_eq!(res.body, format!("{} false", nobody.id));
    // Signing in is required, as with `AuthUser`: off to the login page...
    let res = app.get("/shop/me").send().await;
    assert_eq!(res.status, 302);
    assert_eq!(res.headers.get("location").unwrap(), "/login");
    // ...unless the handler takes it as optional.
    assert_eq!(app.get("/shop/visitor").send().await.body, "anonymous");
    let res = app.get("/shop/visitor").as_user(&clerk).send().await;
    assert_eq!(res.body, "member");

    assert_eq!(app.get("/shop/currency").send().await.body, "CHF");
}

#[actix_web::test]
async fn page_contexts_and_injectors_layer_under_the_apps() {
    let app = test_app().await;
    let res = app.get("/shop/page").send().await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.body, "module-context|app|app|yes");
}

#[actix_web::test]
async fn module_api_paths_join_the_apps_document() {
    let app = test_app().await;
    let doc = app.get("/api/openapi.json").send().await.json();
    assert_eq!(doc["paths"]["/api/shop"]["get"]["summary"], "Shop items");
    assert_eq!(doc["paths"]["/api/app"]["get"]["summary"], "App items");
}

#[actix_web::test]
async fn commands_run_with_their_arguments_and_the_app_shadows_a_module() {
    let app = test_app().await;
    app.run_command("hello", &[]).await.unwrap();
    app.run_command("note", &["one", "two"]).await.unwrap();
    let notes: Vec<String> = sqlx::query_scalar("SELECT text FROM notes ORDER BY id")
        .fetch_all(&app.db)
        .await
        .unwrap();
    assert_eq!(notes, ["app", "one two CHF"]);
    assert!(app.run_command("nope", &[]).await.is_err());
}

#[actix_web::test]
async fn boot_refuses_missing_dependencies_and_bad_config() {
    let err = TestApp::try_new(app(shop().depends_on(["crm"])))
        .await
        .err()
        .unwrap();
    assert!(err.contains("needs module `crm`"), "{err}");

    let err = TestApp::try_new(app(shop().app_config("fse-shop", "currency = 1\n")))
        .await
        .err()
        .unwrap();
    assert!(err.contains("[modules.fse-shop]"), "{err}");
}

#[actix_web::test]
async fn boot_refuses_a_theme_built_without_a_modules_sources() {
    let shop = || shop().app_config("fse-shop", "").has_theme();
    let err = TestApp::try_new(app(shop())).await.err().unwrap();
    assert!(
        err.contains("module `fse-shop` has theme sources") && err.contains("`test`"),
        "{err}"
    );

    // A theme built with the module (fse-ssr writes `modules` into its
    // theme.json) boots.
    let built = Theme::new(
        serde_json::from_value(json!({ "name": "built", "modules": ["fse-shop"] })).unwrap(),
    );
    let app = FrameworkApp::new()
        .theme(built)
        .modules([shop()])
        .models::<AppRole>();
    assert!(TestApp::try_new(app).await.is_ok());
}
