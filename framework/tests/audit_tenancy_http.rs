//! The audit log's access entries with tenancy: what a tenant's admins see
//! of who came in (and who was refused or failed), of memberships and
//! access levels — and what an account sees of its own sign-ins on the
//! portal.

#![deny(warnings)]

use actix_web::http::header::SET_COOKIE;
use full_stack_engine::audit::AuditLog;
use full_stack_engine::tenancy::Tenancy;
use full_stack_engine::testing::{TEST_PASSWORD, TestApp, TestResponse, TestTenant, TestUser};
use full_stack_engine::themes::Theme;
use full_stack_engine::{FrameworkApp, define_roles};
use serde_json::{Value, json};
use sqlx::Row as _;

define_roles! {
    (Owner, "owner", ["all"]),
    (Manager, "manager", ["users.read", "users.write", "tenant_notes.read", "tenant_notes.write"]),
    (Clerk, "clerk", ["tenant_notes.read", "tenant_notes.write"]),
    (Nobody, "nobody", ["none"]),
}

fn theme() -> Theme {
    let mut theme = Theme::new(serde_json::from_value(json!({ "name": "test" })).unwrap());
    for (name, body) in [
        ("login", "LOGIN error={{ error | default(value='') }}"),
        ("register", "REGISTER"),
        ("register-success", "REGISTERED"),
        (
            "settings",
            "SETTINGS {% if sign_ins is defined %}SIGNINS {% for e in sign_ins %}{{ e.action }}\
             {% if e.reason %}({{ e.reason }}){% endif %};{% endfor %}{% endif %}",
        ),
        ("error", "ERROR {{ status }}"),
        ("public/error", "PUBLIC ERROR {{ status }}"),
        ("portal", "PORTAL"),
        (
            "portal/new-tenant",
            "NEW TENANT error={{ error | default(value='') }}",
        ),
        ("users", "USERS"),
        ("user", "USER"),
        ("fse/list", "LIST"),
        ("fse/form", "FORM"),
        ("emails/tenant-invite", "INVITE"),
    ] {
        theme = theme.with_file(&format!("{name}.html"), body);
    }
    theme
}

async fn app() -> TestApp {
    TestApp::new(
        FrameworkApp::new()
            .theme(theme())
            .tenancy(Tenancy::subdomain::<AppRole>())
            .models::<AppRole>()
            .migrator(sqlx::migrate!("./tests/fixtures/tenancy_migrations"))
            .audit_log(AuditLog::default()),
    )
    .await
}

fn cookie(res: &TestResponse, name: &str) -> Option<String> {
    res.headers.get_all(SET_COOKIE).find_map(|value| {
        let value = value.to_str().ok()?;
        let (pair, _) = value.split_once(';').unwrap_or((value, ""));
        let (n, v) = pair.split_once('=')?;
        (n == name).then(|| v.to_string())
    })
}

/// Signs `account` into `tenant` the way a browser does: the tenant's
/// `/login`, the portal's ticket, the handoff. Returns the handoff response.
async fn sign_in(app: &TestApp, tenant: &TestTenant, account: &TestUser) -> TestResponse {
    let login = app.get("/login").on(tenant).send().await;
    let state = cookie(&login, "__Host-fse_handoff").expect("state cookie");
    let open_path = login
        .location()
        .unwrap()
        .strip_prefix("http://localhost")
        .unwrap()
        .to_string();
    let open = app.get(&open_path).as_user(account).send().await;
    let Some(handoff_path) = open
        .location()
        .and_then(|l| l.strip_prefix(&format!("http://{}.localhost", tenant.slug)))
        .map(str::to_string)
    else {
        return open;
    };
    app.get(&handoff_path)
        .on(tenant)
        .header("cookie", &format!("__Host-fse_handoff={state}"))
        .header("user-agent", "TestBrowser/1.0")
        .send()
        .await
}

/// The access entries of a chain, oldest first.
async fn access(db: &sqlx::SqlitePool) -> Vec<Value> {
    sqlx::query(
        "SELECT action, actor_id, actor_email, row_id, data, ip, user_agent FROM fse_audit_log \
         WHERE kind = 'access' ORDER BY seq",
    )
    .fetch_all(db)
    .await
    .unwrap()
    .iter()
    .map(|row| {
        json!({
            "action": row.get::<String, _>("action"),
            "actor_id": row.get::<Option<i64>, _>("actor_id"),
            "actor_email": row.get::<Option<String>, _>("actor_email"),
            "row_id": row.get::<Option<i64>, _>("row_id"),
            "data": serde_json::from_str::<Value>(&row.get::<String, _>("data")).unwrap(),
            "ip": row.get::<Option<String>, _>("ip"),
            "user_agent": row.get::<Option<String>, _>("user_agent"),
        })
    })
    .collect()
}

fn actions(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect()
}

#[actix_web::test]
async fn signing_in_and_out_of_a_tenant_is_logged_there() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let member = app.member(&acme, "m@acme.test", AppRole::Clerk).await;
    let account = app.account("m@acme.test").await;
    let res = sign_in(&app, &acme, &account).await;
    assert!(cookie(&res, "__Host-token").is_some(), "{}", res.body);
    let res = app.post("/logout").on(&acme).as_user(&member).send().await;
    assert!(res.status < 400, "{}", res.body);

    let entries = access(&acme.db).await;
    assert_eq!(actions(&entries), ["sign_in", "sign_out"], "{entries:?}");
    assert_eq!(entries[0]["actor_id"], member.id);
    assert_eq!(entries[0]["actor_email"], "m@acme.test");
    assert_eq!(entries[0]["data"]["role"], "clerk");
    assert_eq!(entries[0]["user_agent"], "TestBrowser/1.0");
    assert!(entries[0]["ip"].is_string(), "{entries:?}");
}

#[actix_web::test]
async fn a_members_failed_login_shows_in_their_tenants() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let globex = app.tenant("globex").await;
    let member = app.member(&acme, "m@acme.test", AppRole::Clerk).await;
    let res = app
        .post("/login")
        .form(&[("email", "m@acme.test"), ("password", "wrong-password-1")])
        .send()
        .await;
    assert!(res.body.contains("invalid_credentials"), "{}", res.body);

    let in_acme = access(&acme.db).await;
    assert_eq!(actions(&in_acme), ["sign_in_failed"], "{in_acme:?}");
    assert_eq!(in_acme[0]["row_id"], member.id);
    assert_eq!(in_acme[0]["data"]["reason"], "wrong_password");
    assert_eq!(in_acme[0]["data"]["where"], "portal");
    // Not a member there: nothing.
    assert!(access(&globex.db).await.is_empty());
    // The account's own history, on the platform.
    let own = access(&app.db).await;
    assert!(actions(&own).contains(&"sign_in_failed"), "{own:?}");

    // A right password: signed in on the portal.
    let res = app
        .post("/login")
        .form(&[("email", "m@acme.test"), ("password", TEST_PASSWORD)])
        .send()
        .await;
    assert_eq!(res.status, 303, "{}", res.body);
    assert!(actions(&access(&app.db).await).contains(&"sign_in"));
}

#[actix_web::test]
async fn refused_entries_are_logged_in_the_tenant() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    // Signed in on the portal, not a member of acme.
    let stranger = app.account("stranger@else.test").await;
    sign_in(&app, &acme, &stranger).await;
    // A member with no access.
    app.member(&acme, "off@acme.test", AppRole::Nobody).await;
    let off = app.account("off@acme.test").await;
    sign_in(&app, &acme, &off).await;

    let entries = access(&acme.db).await;
    assert_eq!(
        actions(&entries),
        ["sign_in_refused", "sign_in_refused"],
        "{entries:?}"
    );
    assert_eq!(entries[0]["data"]["reason"], "not_member");
    assert_eq!(entries[0]["data"]["email"], "stranger@else.test");
    assert_eq!(entries[1]["data"]["reason"], "no_access");
}

#[actix_web::test]
async fn memberships_and_access_levels_are_logged() {
    let app = app().await;
    let acme = app.tenant("acme").await;
    let boss = app.member(&acme, "boss@acme.test", AppRole::Owner).await;
    // Invited, accepted.
    let res = app
        .post("/users/invite")
        .on(&acme)
        .as_user(&boss)
        .form(&[("email", "new@acme.test"), ("role", "clerk")])
        .send()
        .await;
    assert!(res.status < 400, "{}", res.body);
    let newcomer = app.account("new@acme.test").await;
    let invite: i64 = sqlx::query_scalar("SELECT id FROM tenant_invites WHERE email = ?")
        .bind("new@acme.test")
        .fetch_one(&app.db)
        .await
        .unwrap();
    let res = app
        .post(&format!("/invites/{invite}/accept"))
        .as_user(&newcomer)
        .send()
        .await;
    assert!(res.status < 400, "{}", res.body);
    let profile: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind("new@acme.test")
        .fetch_one(&acme.db)
        .await
        .unwrap();
    // Promoted, then removed.
    let res = app
        .post(&format!("/users/{profile}"))
        .on(&acme)
        .as_user(&boss)
        .form(&[("role", "manager")])
        .send()
        .await;
    assert!(res.status < 400, "{}", res.body);
    let res = app
        .delete(&format!("/users/{profile}"))
        .on(&acme)
        .as_user(&boss)
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);

    let entries = access(&acme.db).await;
    assert_eq!(
        actions(&entries),
        [
            "member_invited",
            "member_joined",
            "access_changed",
            "member_removed"
        ],
        "{entries:?}"
    );
    assert_eq!(entries[0]["actor_id"], boss.id);
    assert_eq!(entries[0]["data"]["email"], "new@acme.test");
    assert_eq!(
        entries[2]["data"],
        json!({"old": "clerk", "new": "manager"})
    );
    assert_eq!(entries[3]["row_id"], profile);
    assert_eq!(entries[3]["data"]["email"], "new@acme.test");
}

#[actix_web::test]
async fn a_new_tenant_starts_its_log_and_every_chain_verifies() {
    let app = app().await;
    let founder = app.account("founder@new.test").await;
    let res = app
        .post("/tenants/new")
        .as_user(&founder)
        .form(&[("name", "Neu GmbH"), ("slug", "neu")])
        .send()
        .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let own = access(&app.db).await;
    assert!(actions(&own).contains(&"tenant_created"), "{own:?}");
    app.run_command("audit-checkpoint", &[]).await.unwrap();
    app.run_command("audit-verify", &[]).await.unwrap();
}

#[actix_web::test]
async fn an_account_sees_its_own_sign_ins() {
    let app = app().await;
    let account = app.account("me@portal.test").await;
    let res = app
        .post("/login")
        .form(&[
            ("email", "me@portal.test"),
            ("password", "wrong-password-1"),
        ])
        .send()
        .await;
    assert!(res.body.contains("invalid_credentials"));
    let page = app.get("/settings").as_user(&account).send().await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(
        page.body
            .contains("SIGNINS sign_in_failed(wrong_password);"),
        "{}",
        page.body
    );
}
