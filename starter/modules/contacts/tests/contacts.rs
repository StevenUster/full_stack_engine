//! The module tested on its own, as it would be in its own repository: no
//! app, no migrations — the tables come from the snapshots the app's
//! `fse migrate` wrote (`.fse/schema.json`, `.fse/external.json`).

use contacts::count;
use contacts::models::contact::Contact;
use full_stack_engine::FrameworkApp;
use full_stack_engine::define_roles;
use full_stack_engine::testing::TestApp;
use full_stack_engine::themes::Theme;

define_roles! {
    (Admin, "admin", ["all"]),
    (Clerk, "clerk", ["contacts.*"]),
    (None,  "none",  ["none"]),
}

async fn app() -> TestApp {
    TestApp::with_tables(
        FrameworkApp::new()
            .theme(Theme::embedded(&fse_theme_default::DIST))
            .modules([contacts::module()])
            .models::<AppRole>(),
        &[
            include_str!("../.fse/external.json"),
            include_str!("../.fse/schema.json"),
        ],
    )
    .await
}

#[actix_web::test]
async fn import_then_export_round_trips() {
    let app = app().await;
    let clerk = app.user("clerk@test.dev", AppRole::Clerk).await;
    let nobody = app.user("none@test.dev", AppRole::None).await;

    let file = std::env::temp_dir().join(format!("contacts-module-{}.csv", std::process::id()));
    std::fs::write(
        &file,
        "name,email,company\nAda,ada@example.com,\"Engines, Ltd\"\n",
    )
    .unwrap();
    app.run_command("import-contacts", &[file.to_str().unwrap()])
        .await
        .unwrap();
    std::fs::remove_file(file).unwrap();
    assert_eq!(count!(Contact, &app.db, all).await.unwrap(), 1);

    // Default config: comma-separated.
    let res = app.get("/contacts/export.csv").as_user(&clerk).send().await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.body,
        "name,email,company,phone\nAda,ada@example.com,\"Engines, Ltd\","
    );
    assert_eq!(
        app.get("/contacts/export.csv")
            .as_user(&nobody)
            .send()
            .await
            .status,
        404
    );

    // The generated admin, through the wildcard permission.
    let res = app.get("/admin/contacts").as_user(&clerk).send().await;
    assert_eq!(res.status, 200);
    assert!(res.body.contains("Ada"));
}
