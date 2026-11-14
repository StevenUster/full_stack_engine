//! End-to-end tests of the built-in auth module: registration (validation,
//! duplicate handling, optional email verification), login (timing-safe,
//! role gate, cookie, per-account limit), logout (server-side revocation), the
//! full password-reset lifecycle with hashed single-use tokens, and the user
//! admin's escalation guards — driven over real HTTP against the build.rs
//! database (the `users` table is defined once in models_http.rs).

use actix_web::cookie::Cookie;
use actix_web::http::header::{LOCATION, SET_COOKIE};
use actix_web::{App, test, web};
use full_stack_engine::prelude::tera;
use full_stack_engine::auth::{hash_token, issue_reset_token};
use full_stack_engine::{AppData, Env, auth_module, define_roles};
use sqlx::SqlitePool;

define_roles! {
    (Admin, "admin", ["all"]),
    (Manager, "manager", ["users.read", "users.write"]),
    // Carries a permission the manager lacks.
    (Operator, "operator", ["admin_settings.write"]),
    // Carries nothing the manager lacks.
    (Support, "support", ["users.read"]),
    (User, "user", []),
    (None, "none", ["none"]),
}

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// A fresh IP per request: the module's per-IP rate limiters are part of the
/// mounted routes, and these tests intentionally hammer auth endpoints.
fn next_peer() -> std::net::SocketAddr {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("192.0.{}.{}:9999", n / 200, n % 200 + 1)
        .parse()
        .unwrap()
}

fn test_tera() -> tera::Tera {
    let mut t = tera::Tera::default();
    t.autoescape_on(vec![""]);
    for name in ["login", "register", "register-success", "forgot-password"] {
        t.add_raw_template(
            name,
            &format!(
                "{name} error={{{{ error | default(value='') }}}} success={{{{ success | default(value='') }}}}"
            ),
        )
        .unwrap();
    }
    t.add_raw_template(
        "reset-password",
        "reset-password token={{ token }} error={{ error | default(value='') }}",
    )
    .unwrap();
    t.add_raw_template("emails/verify", "VERIFY {{ verify_url }}")
        .unwrap();
    t.add_raw_template("emails/verify-email-change", "CHANGE {{ verify_url }}")
        .unwrap();
    t.add_raw_template(
        "settings",
        "settings {{ current_email }} {{ email_error | default(value='') }} {{ email_success | default(value='') }}",
    )
    .unwrap();
    t.add_raw_template(
        "users",
        "users n={{ rows | length }} {% for r in rows %}{{ r.email }} {% endfor %}",
    )
    .unwrap();
    t.add_raw_template("user", "user {{ email }} {{ role }}")
        .unwrap();
    t.add_raw_template("emails/password-reset", "RESET {{ reset_url }}")
        .unwrap();
    t
}

fn app_data(db: SqlitePool, verification: bool) -> web::Data<AppData> {
    web::Data::new(AppData {
        tera: test_tera(),
        db,
        env: Env::Prod,
        domain: "test.dev".into(),
        protocol: "https".into(),
        config: std::sync::Arc::new(full_stack_engine::testing::config(SECRET)),
        smtp_from: String::new(),
        email_verification_enabled: verification,
        context_injector: None,
        locales: std::collections::HashMap::new(),
        locale_selector: full_stack_engine::i18n::LocaleSelector::default(),
        themes: std::sync::Arc::default(),
    })
}

macro_rules! auth_app {
    ($db:expr, $verification:expr) => {{
        let module = auth_module::module::<AppRole>();
        test::init_service(
            App::new()
                .app_data(app_data($db.clone(), $verification))
                .configure(module.routes.expect("auth module has routes")),
        )
        .await
    }};
}

macro_rules! post_form {
    ($app:expr, $uri:expr, $pairs:expr) => {
        test::call_service(
            $app,
            test::TestRequest::post()
                .uri($uri)
                .peer_addr(next_peer())
                .set_form($pairs)
                .to_request(),
        )
        .await
    };
}

async fn body_string(res: actix_web::dev::ServiceResponse) -> String {
    String::from_utf8(test::read_body(res).await.to_vec()).unwrap()
}

/// The stored form of a single-use token: a SHA-256 hex digest, never the
/// value a link carries.
fn assert_is_token_hash(stored: &str) {
    assert_eq!(stored.len(), 64, "{stored}");
    assert!(
        stored.chars().all(|c| c.is_ascii_hexdigit()),
        "{stored}"
    );
}

fn location_of(res: &actix_web::dev::ServiceResponse) -> String {
    res.headers()
        .get(LOCATION)
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_string()
}

#[actix_web::test]
async fn register_login_logout_and_password_reset() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'flow-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);

    // Validation: mismatched passwords re-render with the error.
    let res = post_form!(
        &app,
        "/register",
        [
            ("first_name", "Flo"),
            ("last_name", "Flow"),
            ("email", "flow-a@test.dev"),
            ("password", "longenough"),
            ("repeat_password", "different"),
        ]
    );
    assert_eq!(
        body_string(res).await,
        "register error=passwords_mismatch success="
    );

    // Valid registration (verification disabled) goes straight to login.
    let res = post_form!(
        &app,
        "/register",
        [
            ("first_name", "Flo"),
            ("last_name", "Flow"),
            ("email", "Flow-A@test.dev"),
            ("password", "longenough"),
            ("repeat_password", "longenough"),
        ]
    );
    assert_eq!(res.status().as_u16(), 303);
    assert_eq!(location_of(&res), "/login");

    // Stored lowercased, hashed, with the self-registration role.
    let (role, password, is_verified): (String, String, bool) = sqlx::query_as(
        "SELECT role, password, is_verified FROM users WHERE email = 'flow-a@test.dev'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(role, "user");
    assert!(password.starts_with("$argon2"));
    assert!(is_verified);

    // Registering the same email again responds exactly like success.
    let res = post_form!(
        &app,
        "/register",
        [
            ("first_name", "Eve"),
            ("last_name", "Sdropper"),
            ("email", "flow-a@test.dev"),
            ("password", "longenough"),
            ("repeat_password", "longenough"),
        ]
    );
    assert_eq!(res.status().as_u16(), 303);
    assert_eq!(location_of(&res), "/login");

    // Wrong password: same page, no cookie.
    let res = post_form!(
        &app,
        "/login",
        [("email", "flow-a@test.dev"), ("password", "wrong-password")]
    );
    assert_eq!(
        body_string(res).await,
        "login error=invalid_credentials success="
    );

    // Correct password: redirect home with an HttpOnly session cookie.
    let res = post_form!(
        &app,
        "/login",
        [("email", "flow-a@test.dev"), ("password", "longenough")]
    );
    assert_eq!(res.status().as_u16(), 303);
    assert_eq!(location_of(&res), "/");
    let set_cookie = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(set_cookie.starts_with("token="), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");

    // Logout clears the cookie.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/logout")
            .peer_addr(next_peer())
            .cookie(Cookie::new("token", "whatever"))
            .to_request(),
    )
    .await;
    assert_eq!(location_of(&res), "/login");
    let cleared = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(cleared.starts_with("token=;"), "{cleared}");

    // Forgot password: unknown address gets the identical success page.
    let res = post_form!(
        &app,
        "/forgot-password",
        [("email", "flow-nobody@test.dev")]
    );
    assert_eq!(
        body_string(res).await,
        "forgot-password error= success=password_reset_sent"
    );

    // Known address: a token is issued — and only its hash lands in the
    // database, so the stored value is no link.
    let res = post_form!(&app, "/forgot-password", [("email", "flow-a@test.dev")]);
    assert_eq!(
        body_string(res).await,
        "forgot-password error= success=password_reset_sent"
    );
    let (user_id, stored): (i64, String) =
        sqlx::query_as("SELECT id, reset_token FROM users WHERE email = 'flow-a@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_is_token_hash(&stored);
    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", stored.as_str()),
            ("password", "newpassword"),
            ("repeat_password", "newpassword")
        ]
    );
    assert!(
        location_of(&res).contains("invalid_token"),
        "the stored hash must not work as a token"
    );

    // The emailed token never leaves the mail; issue one the way an app
    // sending its own set-password link does (replacing the emailed one).
    let token = issue_reset_token(&db, user_id).await.unwrap();
    let (stored,): (String,) = sqlx::query_as("SELECT reset_token FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_ne!(stored, token);
    assert_eq!(stored, hash_token(&token));

    // Reset form needs its token; a short password bounces back.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/reset-password?token={token}"))
            .peer_addr(next_peer())
            .to_request(),
    )
    .await;
    assert_eq!(
        body_string(res).await,
        format!("reset-password token={token} error=")
    );
    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", token.as_str()),
            ("password", "short"),
            ("repeat_password", "short")
        ]
    );
    assert_eq!(res.status().as_u16(), 303);
    assert!(location_of(&res).contains("password_too_short"));

    // A bogus token never consumes anything.
    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", "bogus"),
            ("password", "newpassword"),
            ("repeat_password", "newpassword")
        ]
    );
    assert!(location_of(&res).contains("invalid_token"));

    // The real token sets the new password, clears itself, and bumps
    // sessions_valid_after so old JWTs die.
    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", token.as_str()),
            ("password", "newpassword"),
            ("repeat_password", "newpassword")
        ]
    );
    assert_eq!(location_of(&res), "/logout");
    let (reset_token, valid_after): (Option<String>, i64) = sqlx::query_as(
        "SELECT reset_token, sessions_valid_after FROM users WHERE email = 'flow-a@test.dev'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(reset_token.is_none());
    assert!(valid_after > 0);

    // Single use: the same link a second time changes nothing.
    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", token.as_str()),
            ("password", "thirdpassword"),
            ("repeat_password", "thirdpassword")
        ]
    );
    assert!(location_of(&res).contains("invalid_token"));

    // Old password dead, new one works.
    let res = post_form!(
        &app,
        "/login",
        [("email", "flow-a@test.dev"), ("password", "longenough")]
    );
    assert_eq!(
        body_string(res).await,
        "login error=invalid_credentials success="
    );
    let res = post_form!(
        &app,
        "/login",
        [("email", "flow-a@test.dev"), ("password", "newpassword")]
    );
    assert_eq!(res.status().as_u16(), 303);
}

/// Addresses are stored lower-cased; signing in and asking for a reset with
/// the address typed differently must still find the account. SQLite's `=`
/// is case-sensitive, so a lookup with the address as typed used to fail the
/// login and silently send no reset mail.
#[actix_web::test]
async fn login_and_password_reset_ignore_email_case() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'case-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);
    let res = post_form!(
        &app,
        "/register",
        [
            ("first_name", "Anna"),
            ("last_name", "Case"),
            ("email", "case-anna@test.dev"),
            ("password", "longenough"),
            ("repeat_password", "longenough"),
        ]
    );
    assert_eq!(res.status().as_u16(), 303);

    let res = post_form!(
        &app,
        "/login",
        [("email", " Case-Anna@TEST.dev "), ("password", "longenough")]
    );
    assert_eq!(res.status().as_u16(), 303, "the mixed-case address signs in");
    assert!(
        res.headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("token="),
    );

    let res = post_form!(&app, "/forgot-password", [("email", "CASE-ANNA@test.dev")]);
    assert_eq!(
        body_string(res).await,
        "forgot-password error= success=password_reset_sent"
    );
    let (token,): (Option<String>,) =
        sqlx::query_as("SELECT reset_token FROM users WHERE email = 'case-anna@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(token.is_some(), "the reset was requested for the account");
}

#[actix_web::test]
async fn email_verification_gate() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'verify-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, true);

    // Registration with verification enabled: register-success + a token.
    let res = post_form!(
        &app,
        "/register",
        [
            ("first_name", "Vera"),
            ("last_name", "Fied"),
            ("email", "verify-a@test.dev"),
            ("password", "longenough"),
            ("repeat_password", "longenough"),
        ]
    );
    assert_eq!(location_of(&res), "/register-success");
    let (stored, is_verified): (String, bool) = sqlx::query_as(
        "SELECT verification_token, is_verified FROM users WHERE email = 'verify-a@test.dev'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!is_verified);
    assert_is_token_hash(&stored);

    // Unverified accounts can't log in.
    let res = post_form!(
        &app,
        "/login",
        [("email", "verify-a@test.dev"), ("password", "longenough")]
    );
    assert_eq!(body_string(res).await, "login error=confirm_email success=");

    // A wrong token verifies nothing; the real one flips the account.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/verify-email?token=bogus")
            .peer_addr(next_peer())
            .to_request(),
    )
    .await;
    assert_eq!(body_string(res).await, "login error=invalid_token success=");

    // Nor does the stored value: a leaked database verifies nobody.
    let verify = |token: String| {
        test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/verify-email?token={token}"))
                .peer_addr(next_peer())
                .to_request(),
        )
    };
    let res = verify(stored).await;
    assert_eq!(body_string(res).await, "login error=invalid_token success=");

    // The emailed link carries the raw token; plant a known one to follow it.
    sqlx::query("UPDATE users SET verification_token = ? WHERE email = 'verify-a@test.dev'")
        .bind(hash_token("known-verification-token"))
        .execute(&db)
        .await
        .unwrap();
    let res = verify("known-verification-token".into()).await;
    assert_eq!(
        body_string(res).await,
        "login error= success=email_confirmed"
    );
    // Single use.
    let res = verify("known-verification-token".into()).await;
    assert_eq!(body_string(res).await, "login error=invalid_token success=");

    let res = post_form!(
        &app,
        "/login",
        [("email", "verify-a@test.dev"), ("password", "longenough")]
    );
    assert_eq!(res.status().as_u16(), 303);
    assert_eq!(location_of(&res), "/");
}

/// Mint a session cookie for an existing (or upserted) user with the given
/// role — mirrors what a successful login issues.
async fn session_for(db: &SqlitePool, email: &str, role: AppRole) -> Cookie<'static> {
    use full_stack_engine::auth::create_jwt;
    use full_stack_engine::structs::User;

    let id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, password, role, sessions_valid_after) VALUES (?, 'x', ?, 0) \
         ON CONFLICT(email) DO UPDATE SET role = excluded.role RETURNING id",
    )
    .bind(email)
    .bind(role.as_str())
    .fetch_one(db)
    .await
    .unwrap();
    let user = User::<AppRole> {
        id,
        email: email.to_string(),
        password: String::new(),
        role,
        created_at: chrono::Utc::now().naive_utc(),
        is_verified: true,
        verification_token: None,
    };
    Cookie::new("token", create_jwt(&user, SECRET).unwrap())
}

#[actix_web::test]
async fn settings_email_change_and_account_delete() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'settings-%'")
        .execute(&db)
        .await
        .unwrap();

    // Verification enabled: email changes go through a pending token.
    let app = auth_app!(db, true);
    let me = session_for(&db, "settings-a@test.dev", AppRole::User).await;

    // Settings page needs auth.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/settings")
            .peer_addr(next_peer())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 302); // -> /login

    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/settings")
            .peer_addr(next_peer())
            .cookie(me.clone())
            .to_request(),
    )
    .await;
    let body = body_string(res).await;
    assert!(body.contains("settings-a@test.dev"), "{body}");

    // Requesting a change to an in-use address is rejected.
    session_for(&db, "settings-taken@test.dev", AppRole::User).await;
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/settings/change-email")
            .peer_addr(next_peer())
            .cookie(me.clone())
            .set_form([("new_email", "settings-taken@test.dev")])
            .to_request(),
    )
    .await;
    assert!(body_string(res).await.contains("email_in_use"));

    // A fresh address stores a pending change...
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/settings/change-email")
            .peer_addr(next_peer())
            .cookie(me.clone())
            .set_form([("new_email", "settings-new@test.dev")])
            .to_request(),
    )
    .await;
    assert!(body_string(res).await.contains("email_verification_sent"));
    let (pending, stored): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pending_email, email_change_token FROM users WHERE email = 'settings-a@test.dev'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(pending.as_deref(), Some("settings-new@test.dev"));
    let stored = stored.unwrap();
    assert_is_token_hash(&stored);

    let confirm = |token: &str| {
        test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/verify-email-change?token={token}"))
                .peer_addr(next_peer())
                .to_request(),
        )
    };
    // The stored value is no link...
    let res = confirm(&stored).await;
    assert_eq!(body_string(res).await, "login error=invalid_token success=");

    // ...the emailed token completes it, revoking existing sessions.
    sqlx::query("UPDATE users SET email_change_token = ? WHERE email = 'settings-a@test.dev'")
        .bind(hash_token("known-change-token"))
        .execute(&db)
        .await
        .unwrap();
    let res = confirm("known-change-token").await;
    assert_eq!(location_of(&res), "/logout");
    let (valid_after,): (i64,) = sqlx::query_as(
        "SELECT sessions_valid_after FROM users WHERE email = 'settings-new@test.dev'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(valid_after > 0);

    // Deleting the account removes the row (session was revoked by the email
    // change, so mint a fresh one).
    //
    // `sessions_valid_after` has second granularity and a token is only
    // accepted when its `iat` is strictly greater, so a session minted in the
    // same second as the revocation is rejected — deliberately, so a token
    // stolen during that second cannot outlive the revocation. A real user
    // takes longer than a second to get back through /logout and /login; the
    // test compresses that by stepping the cutoff back one second instead of
    // sleeping.
    let user_id: i64 =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'settings-new@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();
    sqlx::query("UPDATE users SET sessions_valid_after = sessions_valid_after - 1 WHERE id = ?")
        .bind(user_id)
        .execute(&db)
        .await
        .unwrap();
    full_stack_engine::auth::invalidate_session_cache(user_id);

    let me = session_for(&db, "settings-new@test.dev", AppRole::User).await;
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/settings/delete-account")
            .peer_addr(next_peer())
            .cookie(me)
            .to_request(),
    )
    .await;
    assert_eq!(location_of(&res), "/logout");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE email = 'settings-new@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[actix_web::test]
async fn user_admin_permissions_and_escalation_guards() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'admin-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);

    let admin = session_for(&db, "admin-boss@test.dev", AppRole::Admin).await;
    let manager = session_for(&db, "admin-manager@test.dev", AppRole::Manager).await;
    let plain = session_for(&db, "admin-plain@test.dev", AppRole::User).await;
    let target_id: i64 =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'admin-plain@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();

    // users.read gates the list.
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/users")
            .peer_addr(next_peer())
            .cookie(plain.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/users?search=admin-")
            .peer_addr(next_peer())
            .cookie(manager.clone())
            .to_request(),
    )
    .await;
    let body = body_string(res).await;
    assert!(body.contains("admin-plain@test.dev"), "{body}");

    // A users.write holder without admin cannot hand out the admin role...
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/users/{target_id}"))
            .peer_addr(next_peer())
            .cookie(manager.clone())
            .set_form([("role", "admin")])
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);

    // ...nor touch an admin account.
    let boss_id: i64 =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'admin-boss@test.dev'")
            .fetch_one(&db)
            .await
            .unwrap();
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("/users/{boss_id}"))
            .peer_addr(next_peer())
            .cookie(manager.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);

    // Unknown role strings are rejected, not mapped to the fallback role.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/users/{target_id}"))
            .peer_addr(next_peer())
            .cookie(admin.clone())
            .set_form([("role", "supervisor")])
            .to_request(),
    )
    .await;
    assert!(res.status().is_client_error());

    // An admin can promote; the target's sessions are revoked.
    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/users/{target_id}"))
            .peer_addr(next_peer())
            .cookie(admin.clone())
            .set_form([("role", "manager")])
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 302);
    let (role, valid_after): (String, i64) =
        sqlx::query_as("SELECT role, sessions_valid_after FROM users WHERE id = ?")
            .bind(target_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(role, "manager");
    assert!(valid_after > 0);

    // Manager (non-admin) can delete a non-admin account.
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("/users/{target_id}"))
            .peer_addr(next_peer())
            .cookie(manager)
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 200);
}

/// A user id by address.
async fn id_of(db: &SqlitePool, email: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(email)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Logging out revokes the session server-side: the token itself stops
/// working — a copy taken before the logout too — and, since revocation is a
/// per-user cutoff, so does every other device's.
#[actix_web::test]
async fn logout_revokes_the_session_on_every_device() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'logout-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);
    let laptop = session_for(&db, "logout-a@test.dev", AppRole::User).await;
    let phone = session_for(&db, "logout-a@test.dev", AppRole::User).await;
    let settings = |cookie: Cookie<'static>| {
        test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/settings")
                .peer_addr(next_peer())
                .cookie(cookie)
                .to_request(),
        )
    };
    assert_eq!(settings(phone.clone()).await.status().as_u16(), 200);

    let res = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/logout")
            .peer_addr(next_peer())
            .cookie(laptop.clone())
            .to_request(),
    )
    .await;
    assert_eq!(location_of(&res), "/login");
    let cleared = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(cleared.starts_with("token=;"), "{cleared}");

    // The token the cookie held, replayed: rejected, not merely forgotten.
    let res = settings(laptop).await;
    assert_eq!(res.status().as_u16(), 302);
    assert_eq!(location_of(&res), "/login");
    // Every device.
    assert_eq!(settings(phone.clone()).await.status().as_u16(), 302);

    // A token that is already revoked revokes nothing: someone holding a
    // stolen, since-revoked token cannot sign its owner out of the sessions
    // they started afterwards.
    let id = id_of(&db, "logout-a@test.dev").await;
    let later = chrono::Utc::now().timestamp() + 3600;
    sqlx::query("UPDATE users SET sessions_valid_after = ? WHERE id = ?")
        .bind(later)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    full_stack_engine::auth::invalidate_session_cache(id);
    let res = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/logout")
            .peer_addr(next_peer())
            .cookie(phone)
            .to_request(),
    )
    .await;
    assert_eq!(location_of(&res), "/login");
    let cutoff: i64 = sqlx::query_scalar("SELECT sessions_valid_after FROM users WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(cutoff, later, "a revoked token must not move the cutoff");
}

/// `users.write` lets an account manage others, never outgrow itself.
#[actix_web::test]
async fn user_admin_cannot_grant_or_manage_beyond_its_own_permissions() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'grant-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);

    let admin = session_for(&db, "grant-admin@test.dev", AppRole::Admin).await;
    let manager = session_for(&db, "grant-manager@test.dev", AppRole::Manager).await;
    session_for(&db, "grant-plain@test.dev", AppRole::User).await;
    session_for(&db, "grant-operator@test.dev", AppRole::Operator).await;
    let admin_id = id_of(&db, "grant-admin@test.dev").await;
    let manager_id = id_of(&db, "grant-manager@test.dev").await;
    let plain_id = id_of(&db, "grant-plain@test.dev").await;
    let operator_id = id_of(&db, "grant-operator@test.dev").await;

    let set_role = |cookie: &Cookie<'static>, id: i64, role: &str| {
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri(&format!("/users/{id}"))
                .peer_addr(next_peer())
                .cookie(cookie.clone())
                .set_form([("role", role)])
                .to_request(),
        )
    };
    let role_of = |id: i64| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT role FROM users WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };

    // A role carrying a permission the manager lacks (`admin_settings.write`):
    // refused, though it is not an admin role.
    let res = set_role(&manager, plain_id, "operator").await;
    assert_eq!(res.status().as_u16(), 401);
    assert_eq!(role_of(plain_id).await, "user");

    // Its own role — even to one it covers.
    let res = set_role(&manager, manager_id, "support").await;
    assert_eq!(res.status().as_u16(), 401);
    assert_eq!(role_of(manager_id).await, "manager");

    // An account whose current role carries more than the manager has: not
    // changed, not deleted.
    let res = set_role(&manager, operator_id, "user").await;
    assert_eq!(res.status().as_u16(), 401);
    assert_eq!(role_of(operator_id).await, "operator");
    let res = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("/users/{operator_id}"))
            .peer_addr(next_peer())
            .cookie(manager.clone())
            .to_request(),
    )
    .await;
    assert_eq!(res.status().as_u16(), 401);
    assert_eq!(role_of(operator_id).await, "operator");

    // A role name no role has: a validation error, never a panic.
    for bogus in ["superuser", "", "none ish"] {
        let res = set_role(&manager, plain_id, bogus).await;
        assert_eq!(res.status().as_u16(), 400, "{bogus:?}");
    }

    // Within its own permissions: allowed, stored canonically, and the
    // target's sessions are revoked.
    let res = set_role(&manager, plain_id, " Support ").await;
    assert_eq!(res.status().as_u16(), 302);
    assert_eq!(role_of(plain_id).await, "support");
    let valid_after: i64 =
        sqlx::query_scalar("SELECT sessions_valid_after FROM users WHERE id = ?")
            .bind(plain_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(valid_after > 0);

    // An admin covers every role — but cannot change its own either.
    let res = set_role(&admin, plain_id, "operator").await;
    assert_eq!(res.status().as_u16(), 302);
    assert_eq!(role_of(plain_id).await, "operator");
    let res = set_role(&admin, admin_id, "user").await;
    assert_eq!(res.status().as_u16(), 401);
    assert_eq!(role_of(admin_id).await, "admin");
}

/// Login is limited per address *and* account: a crowd behind one address
/// signs in fine, while one account from one address gets a handful of
/// attempts and then one a minute.
#[actix_web::test]
async fn login_is_limited_per_account_but_tolerates_a_shared_address() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    let app = auth_app!(db, false);
    let nat: std::net::SocketAddr = "198.51.100.77:9999".parse().unwrap();
    let login = |email: String, peer: std::net::SocketAddr| {
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/login")
                .peer_addr(peer)
                .set_form([("email", email.as_str()), ("password", "wrong-password")])
                .to_request(),
        )
    };

    // An event's Wi-Fi: many people, one address. The old one-per-10-seconds
    // per-address limit refused the second of them.
    for i in 0..6 {
        let res = login(format!("nat-{i}@test.dev"), nat).await;
        assert_eq!(res.status().as_u16(), 200, "attempt {i}");
    }

    // One account from that address: five attempts, then refused.
    for i in 0..5 {
        let res = login("nat-target@test.dev".into(), nat).await;
        assert_eq!(res.status().as_u16(), 200, "attempt {i}");
    }
    let res = login("nat-target@test.dev".into(), nat).await;
    assert_eq!(res.status().as_u16(), 429);
    assert!(res.headers().contains_key("retry-after"));
    // However the address is typed.
    let res = login(" NAT-Target@TEST.dev ".into(), nat).await;
    assert_eq!(res.status().as_u16(), 429);

    // The same account from elsewhere keeps its attempts: nobody can lock a
    // user out from another address.
    let res = login("nat-target@test.dev".into(), next_peer()).await;
    assert_eq!(res.status().as_u16(), 200);
}

#[actix_web::test]
async fn forgot_password_tolerates_a_shared_address_but_not_one_inbox() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    let app = auth_app!(db, false);
    let nat: std::net::SocketAddr = "198.51.100.78:9999".parse().unwrap();
    let forgot = |email: &'static str| {
        test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/forgot-password")
                .peer_addr(nat)
                .set_form([("email", email)])
                .to_request(),
        )
    };

    // The old limit was one an hour for the whole address.
    for email in ["inbox-1@test.dev", "inbox-2@test.dev", "inbox-3@test.dev"] {
        assert_eq!(forgot(email).await.status().as_u16(), 200, "{email}");
    }
    // One inbox: two (the first went to spam), then refused.
    assert_eq!(forgot("inbox-x@test.dev").await.status().as_u16(), 200);
    assert_eq!(forgot("inbox-x@test.dev").await.status().as_u16(), 200);
    assert_eq!(forgot("inbox-x@test.dev").await.status().as_u16(), 429);
}

#[actix_web::test]
async fn an_expired_reset_token_changes_nothing() {
    let db = SqlitePool::connect(env!("DATABASE_URL")).await.unwrap();
    sqlx::query("DELETE FROM users WHERE email LIKE 'expired-%'")
        .execute(&db)
        .await
        .unwrap();
    let app = auth_app!(db, false);
    session_for(&db, "expired-a@test.dev", AppRole::User).await;
    let id = id_of(&db, "expired-a@test.dev").await;

    let token = issue_reset_token(&db, id).await.unwrap();
    sqlx::query("UPDATE users SET reset_token_expires_at = ? WHERE id = ?")
        .bind(chrono::Utc::now().naive_utc() - chrono::Duration::minutes(1))
        .bind(id)
        .execute(&db)
        .await
        .unwrap();

    let res = post_form!(
        &app,
        "/reset-password",
        [
            ("token", token.as_str()),
            ("password", "newpassword"),
            ("repeat_password", "newpassword")
        ]
    );
    assert!(location_of(&res).contains("invalid_token"));
    let password: String = sqlx::query_scalar("SELECT password FROM users WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(password, "x", "the password is unchanged");

    // And there is no token to issue for a user that does not exist.
    assert!(issue_reset_token(&db, i64::MAX).await.is_err());
}
