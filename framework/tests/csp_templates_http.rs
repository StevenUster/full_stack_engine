//! The CSP nonce reaches exactly the theme's own scripts, through the
//! production stack (`TestApp`): templates are marked when the theme is
//! loaded, so a `<script>` that a context value smuggles into the page via
//! `| safe` is served without the nonce and refused by the browser — and the
//! placeholder that marks the theme's tags never leaves the server, not in a
//! page and not in a rendered email.

#![deny(warnings)]

use actix_web::{HttpRequest, web};
use full_stack_engine::prelude::RenderTplExt;
use full_stack_engine::testing::TestApp;
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Admin, "admin", ["all"]),
    (None, "none", ["none"]),
}

const INJECTED: &str = "<script>steal(document.cookie)</script>";

fn theme() -> Theme {
    Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap())
        .with_file(
            "page.html",
            "<html><head><script>hydrate()</script>\
             <script type=\"application/json\" id=\"__fse-props__\"></script></head>\
             <body>{{ comment | safe }}</body></html>",
        )
        .with_file(
            "emails/note.html",
            "<p>Hello {{ name }}</p><script>track()</script>",
        )
}

fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/page",
        web::get().to(|req: HttpRequest| async move {
            req.render_tpl("page", &json!({ "comment": INJECTED })).await
        }),
    );
}

#[actix_web::test]
async fn only_the_themes_scripts_get_the_nonce() {
    let app = TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(routes)
            .models::<AppRole>(),
    )
    .await;
    let res = app.get("/page").send().await;
    assert_eq!(res.status, 200, "{}", res.body);

    let policy = res
        .headers
        .get("content-security-policy")
        .expect("a policy")
        .to_str()
        .unwrap()
        .to_string();
    let nonce = policy
        .split("'nonce-")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .expect("the production policy names a nonce")
        .to_string();

    // The theme's script carries exactly the policy's nonce…
    assert!(
        res.body
            .contains(&format!(r#"<script nonce="{nonce}">hydrate()</script>"#)),
        "{}",
        res.body
    );
    // …the one the context smuggled in carries none, so it does not run.
    assert!(res.body.contains(INJECTED), "{}", res.body);
    assert_eq!(res.body.matches("nonce=").count(), 1, "{}", res.body);
    // Page props were still filled in, and no placeholder escaped.
    assert!(res.body.contains(r#"id="__fse-props__">{"#), "{}", res.body);
    assert!(!res.body.contains("fse-csp-"), "{}", res.body);
}

#[actix_web::test]
async fn rendered_emails_never_carry_the_placeholder() {
    let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let data = full_stack_engine::testing::app_data(
        db,
        [theme()],
        "fse-test-secret-0123456789abcdef-0123456789",
    );
    let html = data
        .render_email("emails/note", &json!({ "name": "Anna" }))
        .await
        .unwrap();
    assert_eq!(html, "<p>Hello Anna</p><script>track()</script>");
}
