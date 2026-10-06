//! The local example module (`modules/contacts`, enabled in fse.toml by
//! `fse module add modules/contacts`) is part of the production stack like
//! the app's own models: its generated admin, its permissions, its sidebar
//! entry and its translations.

use contacts::models::contact::Contact;
use full_stack_engine::testing::TestApp;
use starter::{AppRole, count};

#[actix_web::test]
async fn the_contacts_module_is_part_of_the_app() {
    let app = TestApp::new(starter::app()).await;
    let manager = app.user("manager@test.dev", AppRole::Manager).await;
    let user = app.user("user@test.dev", AppRole::User).await;

    // Plain users lack contacts.read: no page, no sidebar entry.
    assert_eq!(
        app.get("/admin/contacts")
            .as_user(&user)
            .send()
            .await
            .status,
        404
    );
    // (Attributes escape `/` as `&#x2F;`.)
    let entry = r#"href="&#x2F;admin&#x2F;contacts""#;
    let settings = app.get("/settings").as_user(&user).send().await;
    assert_eq!(settings.status, 200);
    assert!(!settings.body.contains(entry));

    // Managers get the module's sidebar entry, labelled from its locales.
    let res = app.get("/admin/contacts").as_user(&manager).send().await;
    assert_eq!(res.status, 200);
    assert!(res.body.contains(entry), "sidebar entry");
    assert!(res.body.contains("Contacts"));

    let res = app
        .post("/admin/contacts/create")
        .as_user(&manager)
        .form(&[("name", "Ada Lovelace"), ("company", "Analytical Engines")])
        .send()
        .await;
    assert!(res.status == 303 || res.status == 302, "{}", res.status);

    let list = app.get("/admin/contacts").as_user(&manager).send().await;
    assert!(list.body.contains("Ada Lovelace"));
    assert!(list.body.contains("Analytical Engines"));

    // The app queries the module's table like its own (the ORM finds it
    // through .fse/external.json, written by `fse migrate`).
    assert_eq!(count!(Contact, &app.db, all).await.unwrap(), 1);
    assert_eq!(
        count!(Contact, &app.db, company == "Analytical Engines")
            .await
            .unwrap(),
        1
    );
}
