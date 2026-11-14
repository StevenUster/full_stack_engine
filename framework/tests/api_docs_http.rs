//! The API documentation over the production stack (`TestApp`): the spec
//! shows each caller only the models they may call, and `/api/docs` runs
//! under its own policy — no inline script, the pinned CDN directory only,
//! and integrity hashes on what comes from there.
#![deny(warnings)]

use full_stack_engine::models::openapi::ApiDocs;
use full_stack_engine::prelude::model;
use full_stack_engine::testing::TestApp;
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Admin, "admin", ["all"]),
    (Clerk, "clerk", ["api_ledgers.read"]),
    (None, "none", ["none"]),
}

/// Public: anyone may call its API.
#[model(public_read = slug, api)]
pub struct ApiNotice {
    pub id: i64,
    #[orm(unique)]
    pub slug: String,
    pub title: String,
}

/// Not public: only a role with `api_ledgers.read` may call its API.
#[model(api)]
pub struct ApiLedger {
    pub id: i64,
    #[ui(private)]
    pub internal_note: String,
    pub amount: f64,
}

async fn test_app() -> TestApp {
    let app = TestApp::new(
        FrameworkApp::new()
            .theme(Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap()))
            .models::<AppRole>()
            .api_docs(ApiDocs::new("Test", "1", "Test API")),
    )
    .await;
    // The session check reads `users`; the spec itself reads no table.
    sqlx::query(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         password TEXT NOT NULL, role TEXT NOT NULL, sessions_valid_after INTEGER NOT NULL)",
    )
    .execute(&app.db)
    .await
    .unwrap();
    app
}

#[actix_web::test]
async fn the_spec_shows_each_caller_the_models_they_may_call() {
    let app = test_app().await;
    let clerk = app.user("clerk@test.dev", AppRole::Clerk).await;
    let nobody = app.user("none@test.dev", AppRole::None).await;

    // Anonymous, or signed in without the permission: the public model
    // only — not the other's path, nor its columns.
    for doc in [
        app.get("/api/openapi.json").send().await.json(),
        app.get("/api/openapi.json").as_user(&nobody).send().await.json(),
    ] {
        assert!(doc["paths"]["/api/api_notices"].is_object());
        assert!(doc["paths"].get("/api/api_ledgers").is_none(), "{doc}");
        assert!(doc["components"]["schemas"].get("ApiLedger").is_none());
        assert!(!doc.to_string().contains("internal_note"));
    }

    // A role that may read ledgers sees them documented.
    let doc = app.get("/api/openapi.json").as_user(&clerk).send().await.json();
    assert!(doc["paths"]["/api/api_notices"].is_object());
    assert!(doc["paths"]["/api/api_ledgers"].is_object());
    assert!(doc["components"]["schemas"]["ApiLedger"].is_object());
}

#[actix_web::test]
async fn the_docs_page_runs_under_its_own_policy() {
    let app = test_app().await;

    let res = app.get("/api/docs").send().await;
    assert_eq!(res.status, 200);
    let policy = res
        .headers
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    // The CDN source ends in `/`, so it covers the files of that version.
    assert!(
        policy.contains("script-src 'self' https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.29.4/;"),
        "{policy}"
    );
    assert!(!policy.contains("script-src 'self' 'unsafe-inline'"), "{policy}");
    // No inline script: every one is loaded from a file, the CDN's with its
    // integrity hash.
    let scripts: Vec<&str> = res.body.match_indices("<script").map(|(at, _)| &res.body[at..]).collect();
    assert_eq!(scripts.len(), 2, "{}", res.body);
    for script in &scripts {
        let tag = &script[..script.find('>').unwrap()];
        assert!(tag.contains(" src="), "{tag}");
    }
    assert!(res.body.contains(r#"integrity="sha384-"#));
    assert!(res.body.contains(r#"<script src="/api/docs.js"></script>"#));

    let res = app.get("/api/docs.js").send().await;
    assert_eq!(res.status, 200);
    assert!(
        res.headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/javascript"))
    );
    assert!(res.body.contains("SwaggerUIBundle"));
}
