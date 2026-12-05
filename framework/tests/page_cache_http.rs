//! Pages are served `Cache-Control: no-store`, through the production stack
//! (`TestApp`). A kept page is shown again on back/forward without asking the
//! server: after a save, going back to a list showed it as it was before the
//! save. The answer to a POST keeps the browser's default, a handler's own
//! policy is never replaced, and nothing but HTML is touched.

#![deny(warnings)]

use actix_web::http::header::CACHE_CONTROL;
use actix_web::{HttpRequest, HttpResponse, web};
use full_stack_engine::prelude::RenderTplExt;
use full_stack_engine::testing::{TestApp, TestResponse};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::json;

define_roles! {
    (Admin, "admin", ["all"]),
    (None, "none", ["none"]),
}

fn theme() -> Theme {
    Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap())
        .with_file("page.html", "<html><body>{{ text }}</body></html>")
        .with_file("public/error.html", "<html><body>{{ status }}</body></html>")
}

async fn page(req: HttpRequest) -> HttpResponse {
    req.render_tpl("page", &json!({ "text": "live data" })).await
}

fn routes(cfg: &mut web::ServiceConfig) {
    // The same page for a GET and as the answer to a POST (a form shown again
    // with its errors).
    cfg.route("/page", web::get().to(page))
        .route("/page", web::post().to(page))
        .route(
            "/cacheable",
            web::get().to(|| async {
                HttpResponse::Ok()
                    .content_type("text/html")
                    .insert_header((CACHE_CONTROL, "public, max-age=60"))
                    .body("<p>the same for everyone</p>")
            }),
        )
        .route(
            "/data.json",
            web::get().to(|| async { HttpResponse::Ok().json(json!({ "a": 1 })) }),
        );
}

async fn app() -> TestApp {
    TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .configure(routes)
            .models::<AppRole>(),
    )
    .await
}

fn cache_control(res: &TestResponse) -> Option<&str> {
    res.headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok())
}

#[actix_web::test]
async fn pages_are_not_kept_by_the_browser() {
    let app = app().await;

    let res = app.get("/page").send().await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(cache_control(&res), Some("no-store"));

    // The themed error page as well.
    let res = app.get("/nowhere").send().await;
    assert_eq!(res.status, 404, "{}", res.body);
    assert_eq!(cache_control(&res), Some("no-store"));
}

#[actix_web::test]
async fn the_answer_to_a_post_keeps_the_browsers_default() {
    let app = app().await;
    let res = app.post("/page").form(&[("name", "")]).send().await;
    assert_eq!(res.status, 200, "{}", res.body);
    // `no-store` here would make going back to it the browser's "Confirm Form
    // Resubmission" page: it can show the page again only from its cache.
    assert_eq!(cache_control(&res), None);
}

#[actix_web::test]
async fn a_handlers_own_policy_and_other_content_are_left_alone() {
    let app = app().await;

    let res = app.get("/cacheable").send().await;
    assert_eq!(cache_control(&res), Some("public, max-age=60"));

    let res = app.get("/data.json").send().await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(cache_control(&res), None);
}
