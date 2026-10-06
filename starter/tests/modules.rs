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
    // ...under the module's own heading (`t.modules.contacts.title`).
    assert!(
        res.body.contains("truncate\">Address book</p>"),
        "sidebar group heading"
    );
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

#[actix_web::test]
async fn contacts_go_out_and_come_back_as_csv() {
    let app = TestApp::new(starter::app()).await;
    let manager = app.user("manager@test.dev", AppRole::Manager).await;
    let user = app.user("user@test.dev", AppRole::User).await;

    // The module's command, run like `./starter import-contacts file.csv`.
    let file = std::env::temp_dir().join(format!("contacts-{}.csv", std::process::id()));
    std::fs::write(
        &file,
        "name;email;company\nAda Lovelace;ada@example.com;\"Engines; Ltd\"\nAlan Turing;;\n",
    )
    .unwrap();
    app.run_command("import-contacts", &[file.to_str().unwrap()])
        .await
        .unwrap();
    std::fs::remove_file(file).unwrap();
    assert_eq!(count!(Contact, &app.db, all).await.unwrap(), 2);

    // Its export route checks contacts.read through `CurrentUser`; the
    // delimiter comes from `[modules.contacts]` in fse.toml.
    assert_eq!(
        app.get("/contacts/export.csv")
            .as_user(&user)
            .send()
            .await
            .status,
        404
    );
    let res = app
        .get("/contacts/export.csv")
        .as_user(&manager)
        .send()
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.body,
        "name;email;company;phone\n\
         Ada Lovelace;ada@example.com;\"Engines; Ltd\";\n\
         Alan Turing;;;"
    );
}

#[actix_web::test]
async fn the_modules_pages_and_theme_parts_are_part_of_the_theme() {
    let app = TestApp::new(starter::app()).await;
    let manager = app.user("manager@test.dev", AppRole::Manager).await;
    let user = app.user("user@test.dev", AppRole::User).await;
    starter::insert!(
        Contact,
        &app.db,
        name = "Grace Hopper".to_string(),
        company = Some("Navy".to_string())
    )
    .await
    .unwrap();

    // A module page, built into the app's theme with the app's layout (its
    // sidebar holds the app's own slot links).
    let res = app.get("/contacts").as_user(&manager).send().await;
    assert_eq!(res.status, 200);
    assert!(res.body.contains("Address book") && res.body.contains("Grace Hopper"));
    assert!(res.body.contains("my-orders"), "app sidebar links");
    assert_eq!(app.get("/contacts").as_user(&user).send().await.status, 404);

    // A dashboard slot contribution, filled by the module's page context
    // for readers only, with the module's own public file.
    // (The widget's text is also in the page's translations, so the icon
    // marks the widget itself.)
    let widget = r#"src="/modules/contacts/contacts.svg""#;
    let home = app.get("/").as_user(&manager).send().await;
    assert!(home.body.contains(widget), "widget");
    assert!(home.body.contains(">1</p>"), "the count");
    let home = app.get("/").as_user(&user).send().await;
    assert!(!home.body.contains(widget));
    let icon = app.get("/modules/contacts/contacts.svg").send().await;
    assert_eq!(icon.status, 200);
    assert!(icon.body.starts_with("<svg"));
}
