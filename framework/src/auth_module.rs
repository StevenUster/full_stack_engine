//! The built-in auth module: login, logout, registration (with optional
//! email verification) and password reset — the flows every app used to
//! copy from the starter, generalized over the app's role enum.
//!
//! Enable it with one builder call:
//!
//! ```ignore
//! FrameworkApp::new()
//!     .module(auth_module::module::<AppRole>())
//! ```
//!
//! Everything is overridable like any module: an app route on the same path
//! wins, and the pages render the `login` / `register` / `register-success`
//! / `forgot-password` / `reset-password` templates plus the
//! `emails/verify` and `emails/password-reset` email templates — the default
//! theme provides them, an app page of the same name replaces one.
//!
//! ## The users-table contract
//!
//! The module speaks to the `users` table through the `[orm.required_columns]`
//! contract (bound-parameter SQL, no string interpolation): `id`, `email`,
//! `password`, `role`, `first_name`, `last_name`, `is_verified`,
//! `verification_token`, `verification_token_expires_at`, `reset_token`,
//! `reset_token_expires_at`, `pending_email`, `email_change_token`,
//! `email_change_token_expires_at`, `sessions_valid_after`, `created_at`.
//! Apps add columns freely (extra NOT NULL columns need defaults so
//! registration can insert).
//!
//! Account settings (`/settings`: change email with verification, send a
//! password reset, delete the account — apps add their own sections through
//! [`crate::FrameworkApp::page_context`] and the theme's `SettingsSections`
//! component, see [`settings_context`]) and the user administration pages
//! (`/users`, guarded by `users.read`/`users.write`) are included. A
//! `users.write` holder can only assign roles whose permissions it holds
//! itself, cannot change its own role, and cannot change or delete an account
//! whose role carries permissions it lacks (see [`Role::is_covered_by`]).
//!
//! ## Single-use tokens
//!
//! Verification, password-reset and email-change links carry a random token;
//! the `users` table stores only its SHA-256 ([`crate::auth::hash_token`]), so
//! a leaked database or backup holds no working link. Tokens issued while they
//! were still stored as they are match no link now — they expire within a day
//! anyway; the user asks for a new one. Apps that send a reset link
//! themselves call [`crate::auth::issue_reset_token`] and never write
//! `reset_token` directly.
//!
//! ## Logout
//!
//! Logging out revokes the session server-side, not just the cookie: a copy
//! of the token stops working too. Revocation is a per-user cutoff
//! ([`crate::auth::revoke_sessions`]), so logging out ends the account's
//! sessions on **every** device.
//!
//! ## Rate limits
//!
//! Per client address (see [`crate::rate_limiter::TrustedProxies`] for what
//! that is behind a proxy) generous enough for a whole NAT — an event's Wi-Fi
//! — to sign in at once, plus, on login and forgot-password, a strict limit
//! per address *and* email so that guessing one account's password from one
//! address stays slow. The numbers and their reasons are the `*_PER_*`
//! constants below.
//!
//! Self-registered accounts get the role named `"user"`
//! (`R::from_role_str("user")` decides what that means for the app).
//!
//! ## The first admin
//!
//! A freshly deployed app has an empty `users` table and no way to log in.
//! The module closes that gap itself: if `ADMIN_EMAIL` and `ADMIN_PASSWORD`
//! are set and no admin account exists yet, one is created at boot (see
//! [`bootstrap_admin`]). Safe to leave the variables set permanently — once an
//! admin exists it is a no-op.

use actix_web::http::header::LOCATION;
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::json;
use tracing::Instrument as _;
use validator::{Validate, ValidationErrors};

use crate::auth::{
    create_jwt, hash_password_async, hash_token, issue_reset_token, new_single_use_token,
    token_expiry, verify_password_async,
};
use crate::error::{AppError, AppResult, ErrorContext as _};
use crate::modules::ModuleDef;
use crate::rate_limiter::{AccountLimit, custom_rate_limiter};
use crate::structs::{Role, User};
use crate::tenancy::RequestDb as _;
use crate::{AppData, RenderTplExt};

/// Role name assigned to self-registered accounts.
const DEFAULT_ROLE: &str = "user";

// Rate limits, as (seconds per request, burst). Everything per client address
// is shared by everyone behind one NAT, so those limits are sized for a crowd
// signing in at once; what keeps a single account safe is the per-account one.

/// `POST /login` per client address: 20 at once, then one every 3 s
/// (20/min). Room for a room full of people at an event's Wi-Fi signing in
/// together; still bounds password spraying across many accounts from one
/// address to 1,200 attempts an hour, each paying an Argon2 verification.
const LOGIN_PER_IP: (u64, u32) = (3, 20);
/// `POST /login` per client address *and* email: 5 at once (typos), then one
/// a minute — 1,440 guesses a day at one account from one address, against
/// the 8,640 the old one-per-10-s per-address limit allowed. Keyed by address
/// as well, so a stranger cannot lock someone out by spending their attempts.
const LOGIN_PER_ACCOUNT: (u64, u32) = (60, 5);
/// `POST /register` per client address: 20 at once, then one every 15 s —
/// an event's sign-up drive gets through, a script creating accounts does not
/// get far.
const REGISTER_PER_IP: (u64, u32) = (15, 20);
/// `POST /forgot-password` per client address: 10 at once, then 10 an hour.
/// It sends mail to a caller-chosen address; the old one-an-hour per address
/// left a whole NAT with one reset an hour between them.
const FORGOT_PER_IP: (u64, u32) = (360, 10);
/// `POST /forgot-password` per client address and email: 2 at once (the first
/// mail went to spam), then one every 15 minutes — one address cannot flood
/// one inbox.
const FORGOT_PER_ACCOUNT: (u64, u32) = (900, 2);
/// `POST /reset-password` per client address. The token has 256 random bits,
/// so this guards the Argon2 hash a submission costs rather than the token;
/// sized like login.
const RESET_PER_IP: (u64, u32) = (3, 20);

static LOGIN_ACCOUNT_LIMIT: std::sync::LazyLock<AccountLimit> =
    std::sync::LazyLock::new(|| AccountLimit::every(LOGIN_PER_ACCOUNT.0, LOGIN_PER_ACCOUNT.1));
static FORGOT_ACCOUNT_LIMIT: std::sync::LazyLock<AccountLimit> =
    std::sync::LazyLock::new(|| AccountLimit::every(FORGOT_PER_ACCOUNT.0, FORGOT_PER_ACCOUNT.1));

/// The auth module — pass to [`crate::FrameworkApp::module`]. `R` is the
/// app's role enum from `define_roles!`.
#[must_use]
pub fn module<R: Role>() -> ModuleDef {
    ModuleDef::new("auth")
        .routes(mount::<R>)
        .on_startup(|db| Box::pin(bootstrap_admin::<R>(db)))
}

/// Creates the first admin account from `ADMIN_EMAIL`/`ADMIN_PASSWORD` when
/// the app has none, so a fresh deployment can be logged into without a
/// hand-written migration or a password hash committed to the repository.
///
/// Does nothing when either variable is unset, or when an account already
/// holds an admin role — which makes it safe to leave configured forever, and
/// means it cannot be used to resurrect access to an app whose admin was
/// deliberately removed.
///
/// The role used is the first one `R::all()` reports as admin, so an app with
/// several admin-ish roles gets the one it declared first.
///
/// # Errors
///
/// Returns an error if the password cannot be hashed or the database refuses
/// the read or the insert — which fails the boot, rather than starting an app
/// nobody can administer.
pub async fn bootstrap_admin<R: Role>(
    db: sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (Ok(email), Ok(password)) = (
        std::env::var("ADMIN_EMAIL"),
        std::env::var("ADMIN_PASSWORD"),
    ) else {
        return Ok(());
    };
    let email = crate::text::normalize_email(&email);
    let Some(admin_role) = R::all().iter().find(|role| role.is_admin()) else {
        tracing::warn!(
            "ADMIN_EMAIL is set but no role reports `is_admin`; skipping admin bootstrap"
        );
        return Ok(());
    };
    if email.is_empty() || password.is_empty() {
        tracing::warn!("ADMIN_EMAIL/ADMIN_PASSWORD are set but blank; skipping admin bootstrap");
        return Ok(());
    }

    // Any existing admin, not specifically this email: the point is "can
    // somebody administer this app", and re-running with a different address
    // must not quietly mint a second superuser.
    let admin_names: Vec<&str> = R::all()
        .iter()
        .filter(|role| role.is_admin())
        .map(Role::as_str)
        .collect();
    let mut query = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM users WHERE role IN (");
    let mut separated = query.separated(", ");
    for name in &admin_names {
        separated.push_bind(*name);
    }
    separated.push_unseparated(")");
    let existing: i64 = query.build_query_scalar().fetch_one(&db).await?;
    if existing > 0 {
        return Ok(());
    }

    let hashed = hash_password_async(&password).await?;
    sqlx::query("INSERT INTO users (email, password, role, is_verified) VALUES (?, ?, ?, 1)")
        .bind(&email)
        .bind(&hashed)
        .bind(admin_role.as_str())
        .execute(&db)
        .await?;

    // The address is not a secret and is what makes the line useful; the
    // password is never logged.
    tracing::info!("Bootstrapped the first admin account ({email}) from ADMIN_EMAIL");
    Ok(())
}

pub(crate) fn mount<R: Role>(cfg: &mut web::ServiceConfig) {
    cfg.route("/login", web::get().to(login_form));
    cfg.service(
        web::resource("/login")
            .route(web::post().to(login_submit::<R>))
            .wrap(custom_rate_limiter(LOGIN_PER_IP.0, LOGIN_PER_IP.1)),
    );
    cfg.route("/logout", web::get().to(logout::<R>));
    cfg.route("/logout", web::post().to(logout::<R>));

    cfg.route("/register", web::get().to(register_form));
    cfg.service(
        web::resource("/register")
            .route(web::post().to(register_submit))
            .wrap(custom_rate_limiter(REGISTER_PER_IP.0, REGISTER_PER_IP.1)),
    );
    cfg.route("/register-success", web::get().to(register_success));
    cfg.route("/verify-email", web::get().to(verify_email));

    cfg.route("/forgot-password", web::get().to(forgot_password_form));
    cfg.service(
        // Sends an email to a caller-chosen address; also limited per address
        // and email inside the handler.
        web::resource("/forgot-password")
            .route(web::post().to(forgot_password_submit))
            .wrap(custom_rate_limiter(FORGOT_PER_IP.0, FORGOT_PER_IP.1)),
    );
    cfg.route("/reset-password", web::get().to(reset_password_form));
    cfg.service(
        web::resource("/reset-password")
            .route(web::post().to(reset_password_submit))
            .wrap(custom_rate_limiter(RESET_PER_IP.0, RESET_PER_IP.1)),
    );

    cfg.route("/settings", web::get().to(settings_page::<R>));
    cfg.service(
        // Sends a verification email to a caller-chosen address: a small
        // burst to allow correcting a typo, then one per hour.
        web::resource("/settings/change-email")
            .route(web::post().to(change_email_submit::<R>))
            .wrap(custom_rate_limiter(3600, 3)),
    );
    cfg.route("/verify-email-change", web::get().to(verify_email_change));
    cfg.service(
        // Sends a password-reset email (to the caller's own account).
        web::resource("/settings/password-reset")
            .route(web::post().to(settings_password_reset::<R>))
            .wrap(custom_rate_limiter(3600, 3)),
    );
    cfg.route(
        "/settings/delete-account",
        web::post().to(delete_account::<R>),
    );

    cfg.route("/users", web::get().to(users_list::<R>));
    cfg.route("/users/{id}", web::get().to(user_detail::<R>));
    cfg.route("/users/{id}", web::post().to(user_update::<R>));
    cfg.route("/users/{id}", web::delete().to(user_delete::<R>));
}

// ------------------------------------------------------------------- rows

/// The contract columns login needs, independent of the app's table struct.
#[derive(sqlx::FromRow)]
struct AuthRow {
    id: i64,
    email: String,
    password: String,
    role: String,
    is_verified: bool,
    created_at: chrono::NaiveDateTime,
}

/// The account for an address a person typed. Normalized here, not by each
/// caller: addresses are stored in [`crate::text::normalize_email`]'s form,
/// and the database's `=` is case-sensitive, so a lookup with the address as typed
/// misses `Anna@…` — a failed login, and a reset request that silently sends
/// nothing.
async fn fetch_by_email(db: &sqlx::SqlitePool, email: &str) -> sqlx::Result<Option<AuthRow>> {
    sqlx::query_as::<_, AuthRow>(
        "SELECT id, email, password, role, is_verified, created_at \
         FROM users WHERE email = ?",
    )
    .bind(crate::text::normalize_email(email))
    .fetch_optional(db)
    .await
}

fn now() -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

fn see_other(location: &str) -> HttpResponse {
    HttpResponse::SeeOther()
        .append_header((LOCATION, location.to_string()))
        .finish()
}

// ------------------------------------------------------------------ login

async fn login_form(req: HttpRequest) -> HttpResponse {
    req.render_tpl("login", &json!({})).await
}

#[derive(Deserialize)]
struct LoginForm {
    email: String,
    password: String,
}

/// What a login for an unknown address verifies against, so it costs the same
/// Argon2 work as a wrong password (no timing-based account enumeration).
/// Computed with the live parameters on first use — a hard-coded hash would
/// drift from them, and then the two paths would differ in time again.
static DUMMY_HASH: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

async fn login_submit<R: Role>(
    data: web::Data<AppData>,
    req: HttpRequest,
    form: web::Form<LoginForm>,
) -> AppResult {
    // Before any database or Argon2 work: a refused guess must cost nothing.
    let email = crate::text::normalize_email(&form.email);
    if let Some(refusal) = LOGIN_ACCOUNT_LIMIT.refusal(&req, &email) {
        return Ok(refusal);
    }

    let user = fetch_by_email(&req.db(), &email).await?;
    let account = user.as_ref().map(|u| u.id);

    let dummy_hash = DUMMY_HASH
        .get_or_try_init(|| hash_password_async("dummy_password_for_timing_safety"))
        .await
        .context("hashing the login timing-safety password")?;
    let hash = user.as_ref().map_or(dummy_hash.as_str(), |u| &u.password);

    // Always verify against some hash so a missing account takes as long as
    // a wrong password (no timing-based account enumeration). On the blocking
    // pool: Argon2 inline would stall every connection of this worker.
    let password_ok = verify_password_async(&form.password, hash).await;

    // A stored role no role has is no access, like the declared no-access role.
    let user = user.and_then(|u| {
        let role = R::try_from_role_str(&u.role).filter(|role| !role.is_none())?;
        password_ok.then_some((u, role))
    });
    let Some((user, role)) = user else {
        let reason = match (account, password_ok) {
            (None, _) => "unknown_account",
            (Some(_), false) => "wrong_password",
            (Some(_), true) => "no_access",
        };
        crate::audit::events::login_failed(&req, account, &email, reason).await?;
        return Ok(req
            .render_tpl("login", &json!({"error": "invalid_credentials"}))
            .await);
    };

    if !user.is_verified {
        crate::audit::events::login_failed(&req, account, &email, "unconfirmed").await?;
        return Ok(req
            .render_tpl("login", &json!({"error": "confirm_email"}))
            .await);
    }
    crate::audit::events::by_user(&req, user.id, "sign_in", json!({})).await?;

    let claims_user = User::<R> {
        id: user.id,
        email: user.email,
        password: user.password,
        role,
        created_at: user.created_at,
        is_verified: user.is_verified,
        verification_token: None,
    };
    let jwt = create_jwt(&claims_user, data.jwt_secret())
        .map_err(|e| AppError::Internal(format!("JWT creation error: {e}")))?;

    Ok(HttpResponse::SeeOther()
        .append_header((LOCATION, "/"))
        .cookie(crate::auth::token_cookie_for(&req, &data, jwt))
        .finish())
}

/// Ends the session: revokes it server-side when the request carries one
/// that is still accepted, then clears the cookie.
///
/// Clearing the cookie alone left the token itself valid until it expired — a
/// copy taken from the browser, a proxy log or a shared machine kept working
/// after "log out". Revocation is a per-user cutoff
/// ([`crate::auth::revoke_sessions`]), so this signs the user out on every
/// device. Only a session that is still accepted can revoke: a token that was
/// already revoked (stolen, say, before a password reset) cannot sign its
/// owner out of the sessions they started since.
async fn logout<R: Role>(data: web::Data<AppData>, req: HttpRequest) -> AppResult {
    if let Ok(claims) = crate::auth::read_jwt::<R>(&req)
        && crate::auth::session_is_current(
            &req.db(),
            crate::auth::site_key(&req),
            claims.sub,
            claims.iat,
        )
        .await?
    {
        crate::auth::revoke_sessions(&req.db(), claims.sub).await?;
        crate::audit::events::by_user(&req, claims.sub, "sign_out", json!({})).await?;
    }

    Ok(HttpResponse::SeeOther()
        .append_header((LOCATION, "/login"))
        .cookie(crate::auth::logout_cookie_for(&req, &data))
        .finish())
}

// --------------------------------------------------------------- register

async fn register_form(req: HttpRequest) -> HttpResponse {
    req.render_tpl("register", &json!({})).await
}

async fn register_success(req: HttpRequest) -> HttpResponse {
    req.render_tpl("register-success", &json!({})).await
}

// The `message` on each rule is the template's i18n key, so the locale files
// stay the single place the wording lives (see `locales/*.json`).
#[derive(Deserialize, Validate)]
struct RegisterForm {
    #[validate(length(min = 1, message = "missing_name"))]
    first_name: String,
    #[validate(length(min = 1, message = "missing_name"))]
    last_name: String,
    // A real parser, not `contains('@')`: `a@`, `@b` and `a@b@c` were all
    // accepted before, creating accounts whose verification mail could never
    // be delivered.
    #[validate(email(message = "invalid_email"))]
    email: String,
    #[validate(length(min = 8, message = "password_too_short"))]
    password: String,
    #[validate(must_match(other = "password", message = "passwords_mismatch"))]
    repeat_password: String,
}

impl RegisterForm {
    /// The three fields echoed back into the form on a validation failure.
    fn clone_fields(&self) -> Self {
        self.normalized()
    }

    /// Trimmed, with the email lower-cased — validated and stored in this form,
    /// so `"  "` is not a valid name and `A@B.com` and `a@b.com` are one
    /// account.
    fn normalized(&self) -> Self {
        Self {
            first_name: self.first_name.trim().to_string(),
            last_name: self.last_name.trim().to_string(),
            email: crate::text::normalize_email(&self.email),
            password: self.password.clone(),
            repeat_password: self.repeat_password.clone(),
        }
    }
}

/// The first validation message, in a **declared** priority order.
///
/// `ValidationErrors` is a `HashMap`, so iterating it would show the user a
/// different complaint on each submit when more than one field is wrong.
fn first_error<'a>(errors: &'a ValidationErrors, order: &[&str]) -> &'a str {
    let field_errors = errors.field_errors();
    for field in order {
        if let Some((_, errors)) = field_errors.iter().find(|(name, _)| *name == field)
            && let Some(message) = errors.first().and_then(|e| e.message.as_deref())
        {
            return message;
        }
    }
    "invalid_input"
}

async fn register_submit(
    data: web::Data<AppData>,
    req: HttpRequest,
    form: web::Form<RegisterForm>,
) -> AppResult {
    let form = form.normalized();
    let RegisterForm {
        first_name,
        last_name,
        email,
        ..
    } = form.clone_fields();

    if let Err(errors) = form.validate() {
        // The order the user sees complaints in, kept explicit so it is stable
        // across submits and matches how the form reads top to bottom.
        let error = first_error(
            &errors,
            &[
                "first_name",
                "last_name",
                "password",
                "repeat_password",
                "email",
            ],
        );
        // Values echoed back into the form so the user doesn't retype them.
        return Ok(req
            .render_tpl(
                "register",
                &json!({
                    "first_name": first_name,
                    "last_name": last_name,
                    "email": email,
                    "error": error,
                }),
            )
            .await);
    }

    let hashed_password = hash_password_async(&form.password)
        .await
        .context("hashing the new account's password")?;

    let is_verified = !data.email_verification_enabled;
    // The link gets the token, the row only its hash.
    let (verification_token, verification_hash) = data
        .email_verification_enabled
        .then(new_single_use_token)
        .unzip();
    let expires_at = verification_token.as_ref().map(|_| token_expiry());

    let insert_result = sqlx::query(
        "INSERT INTO users \
         (email, password, role, first_name, last_name, is_verified, \
          verification_token, verification_token_expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&email)
    .bind(&hashed_password)
    .bind(DEFAULT_ROLE)
    .bind(&first_name)
    .bind(&last_name)
    .bind(is_verified)
    .bind(&verification_hash)
    .bind(expires_at)
    .execute(&req.db())
    .await;

    match insert_result {
        Ok(done) => {
            let id = done.last_insert_rowid();
            crate::audit::events::by_user(&req, id, "registered", json!({ "email": email }))
                .await?;
        }
        // The email is already registered. Relying on the UNIQUE constraint
        // (instead of a check-then-insert, which races with a concurrent
        // registration) and responding exactly like a successful
        // registration keeps this endpoint from enumerating accounts.
        Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
            let location = if data.email_verification_enabled {
                "/register-success"
            } else {
                "/login"
            };
            return Ok(see_other(location));
        }
        Err(e) => return Err(AppError::Internal(e.to_string())),
    }

    if data.email_verification_enabled
        && let Some(token) = verification_token
    {
        let verify_url = format!(
            "{}://{}/verify-email?token={token}",
            data.protocol, data.domain
        );
        send_token_email(
            &data,
            &req,
            &email,
            "emails/verify",
            "verify_email",
            &json!({ "verify_url": verify_url }),
        )
        .await?;
        return Ok(see_other("/register-success"));
    }

    Ok(see_other("/login"))
}

/// Renders one of the auth email templates in the request's language and
/// sends it in the background (mail-server hiccups are logged, never shown
/// to the requester).
async fn send_token_email(
    data: &web::Data<AppData>,
    req: &HttpRequest,
    to: &str,
    template: &str,
    locale_section: &str,
    extra: &serde_json::Value,
) -> Result<(), AppError> {
    let t = data.locale(&data.request_lang(req));
    let subject = t[locale_section]["subject"]
        .as_str()
        .unwrap_or("Notification")
        .to_string();
    send_template_mail(data, req, to, template, &subject, extra).await
}

/// Renders the email template `template` in the request's language (`t`,
/// `base_url`, plus `extra`) and sends it with `subject` in the background.
pub(crate) async fn send_template_mail(
    data: &web::Data<AppData>,
    req: &HttpRequest,
    to: &str,
    template: &str,
    subject: &str,
    extra: &serde_json::Value,
) -> Result<(), AppError> {
    let t = data.locale(&data.request_lang(req));
    let mut ctx = json!({
        "t": t,
        "base_url": format!("{}://{}", data.protocol, data.domain),
    });
    if let (Some(obj), Some(extra_obj)) = (ctx.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }

    // `.context` keeps Tera's own explanation — which line, which missing
    // variable — reachable through `source()`, and the request span logs the
    // whole chain once.
    let body = data
        .render_email(template, &ctx)
        .await
        .context(format!("rendering the {template} email"))?;

    let subject = subject.to_string();
    let to = to.to_string();
    let cfg = data.config.clone();
    // Sending is detached so a slow SMTP server doesn't hold the response, but
    // the task is instrumented with the current span: without this the
    // "failed to send" line would arrive with no `request_id` and no way to
    // tie it to the registration it belongs to.
    actix_web::rt::spawn(
        async move {
            if let Err(e) = crate::mail::send_mail(&cfg, &to, &subject, &body).await {
                tracing::error!("Failed to send {subject} email to {to}: {e}");
            }
        }
        .instrument(tracing::Span::current()),
    );
    Ok(())
}

async fn verify_email(
    req: HttpRequest,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> AppResult {
    let Some(token) = query.get("token") else {
        return Ok(HttpResponse::BadRequest().body("Missing token"));
    };

    // An expired token matches no row (`NULL > x` is never true, so a
    // missing expiry can't verify either).
    let updated = sqlx::query(
        "UPDATE users SET is_verified = 1, verification_token = NULL, \
         verification_token_expires_at = NULL \
         WHERE verification_token = ? AND verification_token_expires_at > ?",
    )
    .bind(hash_token(token))
    .bind(now())
    .execute(&req.db())
    .await?
    .rows_affected();

    if updated == 0 {
        return Ok(req
            .render_tpl("login", &json!({"error": "invalid_token"}))
            .await);
    }
    Ok(req
        .render_tpl("login", &json!({"success": "email_confirmed"}))
        .await)
}

// ---------------------------------------------------------- password reset

async fn forgot_password_form(req: HttpRequest) -> HttpResponse {
    req.render_tpl("forgot-password", &json!({})).await
}

#[derive(Deserialize)]
struct ForgotPasswordForm {
    email: String,
}

async fn forgot_password_submit(
    data: web::Data<AppData>,
    req: HttpRequest,
    form: web::Form<ForgotPasswordForm>,
) -> AppResult {
    let success_ctx = json!({"success": "password_reset_sent"});

    // Checked for unknown addresses too, so the limit itself says nothing
    // about which addresses have accounts.
    let email = crate::text::normalize_email(&form.email);
    if let Some(refusal) = FORGOT_ACCOUNT_LIMIT.refusal(&req, &email) {
        return Ok(refusal);
    }

    // Unknown addresses get the exact same response — no enumeration.
    let Some(user) = fetch_by_email(&req.db(), &email).await? else {
        return Ok(req.render_tpl("forgot-password", &success_ctx).await);
    };

    let token = issue_reset_token(&req.db(), user.id).await?;
    crate::audit::events::by_user(&req, user.id, "password_reset_requested", json!({})).await?;

    let reset_url = format!(
        "{}://{}/reset-password?token={token}",
        data.protocol, data.domain
    );
    if send_token_email(
        &data,
        &req,
        &user.email,
        "emails/password-reset",
        "password_reset_email",
        &json!({ "reset_url": reset_url }),
    )
    .await
    .is_err()
    {
        return Ok(req
            .render_tpl("forgot-password", &json!({"error": "send_email_failed"}))
            .await);
    }

    Ok(req.render_tpl("forgot-password", &success_ctx).await)
}

#[derive(Deserialize)]
struct ResetPasswordQuery {
    token: Option<String>,
    error: Option<String>,
}

async fn reset_password_form(req: HttpRequest, query: web::Query<ResetPasswordQuery>) -> AppResult {
    let Some(token) = &query.token else {
        return Ok(see_other("/"));
    };
    let mut ctx = json!({ "token": token });
    if let Some(error) = &query.error {
        ctx["error"] = json!(error);
    }
    Ok(req.render_tpl("reset-password", &ctx).await)
}

#[derive(Deserialize)]
struct ResetPasswordForm {
    token: String,
    password: String,
    repeat_password: String,
}

async fn reset_password_submit(req: HttpRequest, form: web::Form<ResetPasswordForm>) -> AppResult {
    if form.token.is_empty() {
        return Ok(req
            .render_tpl(
                "reset-password",
                &json!({"error": "invalid_token", "token": form.token}),
            )
            .await);
    }
    if form.password.len() < 8 {
        return Ok(see_other(&format!(
            "/reset-password?token={}&error=password_too_short",
            form.token
        )));
    }
    if form.password != form.repeat_password {
        return Ok(see_other(&format!(
            "/reset-password?token={}&error=passwords_mismatch",
            form.token
        )));
    }

    let hashed_password = hash_password_async(&form.password)
        .await
        .context("hashing the reset password")?;

    // Consuming the token clears it, and stamps `sessions_valid_after` so
    // any JWTs issued before the reset are invalidated. Expired tokens match
    // no row; the row holds the token's hash, so that is what is compared.
    //
    // `RETURNING id` so the user's cached session cutoff can be dropped:
    // bumping the column alone would leave outstanding tokens working until the
    // cache entry expired, and a password reset must revoke them now.
    let reset_user_id: Option<i64> = sqlx::query_scalar(
        "UPDATE users SET password = ?, reset_token = NULL, \
         reset_token_expires_at = NULL, sessions_valid_after = ? \
         WHERE reset_token = ? AND reset_token_expires_at > ? \
         RETURNING id",
    )
    .bind(&hashed_password)
    .bind(chrono::Utc::now().timestamp())
    .bind(hash_token(&form.token))
    .bind(now())
    .fetch_optional(&req.db())
    .await?;

    if let Some(id) = reset_user_id {
        crate::auth::invalidate_session_cache(id);
        crate::audit::events::by_user(&req, id, "password_reset", json!({})).await?;
    }

    if reset_user_id.is_none() {
        return Ok(see_other(&format!(
            "/reset-password?token={}&error=invalid_token",
            form.token
        )));
    }
    Ok(see_other("/logout"))
}

// ---------------------------------------------------------------- settings

use crate::auth::AuthUser;

/// The settings page context: current account data plus per-form messages
/// (`overrides`, which win).
///
/// Public for app routes that render the `settings` page themselves — e.g. a
/// form the app added to it (through [`crate::FrameworkApp::page_context`])
/// that re-renders the page with an error:
///
/// ```ignore
/// let ctx = auth_module::settings_context(&data, user_id, json!({"runner_error": "missing_fields"})).await?;
/// Ok(req.render_tpl("settings", &ctx).await)
/// ```
///
/// # Errors
///
/// `NotFound` when the user no longer exists; database errors.
pub async fn settings_context(
    data: &AppData,
    user_id: i64,
    overrides: serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    settings_context_in(&data.db, user_id, overrides).await
}

/// [`settings_context`] on the request's own database (the portal's, with
/// tenancy) — what the module's handlers use.
async fn settings_context_in(
    db: &sqlx::SqlitePool,
    user_id: i64,
    overrides: serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    let (email, first_name, last_name): (String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT email, first_name, last_name FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(db)
            .await?
            .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let mut ctx = json!({
        "current_email": email,
        "first_name": first_name.unwrap_or_default(),
        "last_name": last_name.unwrap_or_default(),
    });
    if let (Some(obj), Some(over)) = (ctx.as_object_mut(), overrides.as_object()) {
        for (k, v) in over {
            obj.insert(k.clone(), v.clone());
        }
    }
    Ok(ctx)
}

async fn settings_page<R: Role>(req: HttpRequest, user: AuthUser<R>) -> AppResult {
    let mut ctx = settings_context_in(&req.db(), user.claims.sub, json!({})).await?;
    // The account's own sign-ins, with the audit log.
    if let Some(sign_ins) =
        crate::audit::routes::account_history(&req, &req.db(), user.claims.sub).await?
    {
        ctx["sign_ins"] = sign_ins;
    }
    Ok(req.render_tpl("settings", &ctx).await)
}

#[derive(Deserialize)]
struct ChangeEmailForm {
    new_email: String,
}

async fn change_email_submit<R: Role>(
    data: web::Data<AppData>,
    req: HttpRequest,
    user: AuthUser<R>,
    form: web::Form<ChangeEmailForm>,
) -> AppResult {
    let new_email = crate::text::normalize_email(&form.new_email);
    let user_id = user.claims.sub;

    let render_settings = |error_or_success: serde_json::Value| async {
        let ctx = settings_context_in(&req.db(), user_id, error_or_success).await?;
        Ok::<HttpResponse, AppError>(req.render_tpl("settings", &ctx).await)
    };

    // Same real parser as registration, so an address that can never receive
    // the confirmation link is rejected before the change is staged.
    if !validator::ValidateEmail::validate_email(&new_email) {
        return render_settings(json!({"email_error": "invalid_email"})).await;
    }

    let current: Option<(String,)> = sqlx::query_as("SELECT email FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&req.db())
        .await?;
    let current_email = current
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?
        .0;
    if current_email == new_email {
        return render_settings(json!({"email_error": "already_current_email"})).await;
    }

    // An attacker could use this to learn that an email exists, but silently
    // hijacking the flow is worse; kept from the starter as-is.
    if fetch_by_email(&req.db(), &new_email).await?.is_some() {
        return render_settings(json!({"email_error": "email_in_use"})).await;
    }

    if !data.email_verification_enabled {
        sqlx::query(
            "UPDATE users SET email = ?, pending_email = NULL, email_change_token = NULL \
             WHERE id = ?",
        )
        .bind(&new_email)
        .bind(user_id)
        .execute(&req.db())
        .await?;
        crate::audit::events::by_user(
            &req,
            user_id,
            "email_changed",
            json!({ "old": current_email, "new": new_email }),
        )
        .await?;
        return render_settings(json!({"email_success": "email_updated"})).await;
    }

    let (token, token_hash) = new_single_use_token();
    sqlx::query(
        "UPDATE users SET pending_email = ?, email_change_token = ?, \
         email_change_token_expires_at = ? WHERE id = ?",
    )
    .bind(&new_email)
    .bind(&token_hash)
    .bind(token_expiry())
    .bind(user_id)
    .execute(&req.db())
    .await?;
    crate::audit::events::by_user(
        &req,
        user_id,
        "email_change_requested",
        json!({ "old": current_email, "new": new_email }),
    )
    .await?;

    let verify_url = format!(
        "{}://{}/verify-email-change?token={token}",
        data.protocol, data.domain
    );
    if send_token_email(
        &data,
        &req,
        &new_email,
        "emails/verify-email-change",
        "verify_email_change",
        &json!({ "verify_url": verify_url }),
    )
    .await
    .is_err()
    {
        return render_settings(json!({"email_error": "send_email_failed"})).await;
    }

    render_settings(json!({"email_success": "email_verification_sent"})).await
}

async fn verify_email_change(
    req: HttpRequest,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> AppResult {
    let Some(token) = query.get("token") else {
        return Ok(req
            .render_tpl("login", &json!({"error": "missing_token"}))
            .await);
    };

    let row: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, pending_email FROM users \
         WHERE email_change_token = ? AND email_change_token_expires_at > ?",
    )
    .bind(hash_token(token))
    .bind(now())
    .fetch_optional(&req.db())
    .await?;

    let Some((user_id, pending_email)) = row else {
        return Ok(req
            .render_tpl("login", &json!({"error": "invalid_token"}))
            .await);
    };
    let Some(new_email) = pending_email else {
        return Ok(req
            .render_tpl("login", &json!({"error": "no_pending_change"}))
            .await);
    };

    // Changing the account email is an identity change: bump
    // `sessions_valid_after` so all previously issued JWTs are rejected, not
    // just the cookie of the browser that clicked the link.
    sqlx::query(
        "UPDATE users SET email = ?, pending_email = NULL, email_change_token = NULL, \
         email_change_token_expires_at = NULL, sessions_valid_after = ? WHERE id = ?",
    )
    .bind(&new_email)
    .bind(chrono::Utc::now().timestamp())
    .bind(user_id)
    .execute(&req.db())
    .await?;
    crate::auth::invalidate_session_cache(user_id);
    crate::audit::events::by_user(&req, user_id, "email_changed", json!({ "new": new_email }))
        .await?;

    Ok(see_other("/logout"))
}

async fn settings_password_reset<R: Role>(
    data: web::Data<AppData>,
    req: HttpRequest,
    user: AuthUser<R>,
) -> AppResult {
    let user_id = user.claims.sub;
    let email: (String,) = sqlx::query_as("SELECT email FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&req.db())
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    let token = issue_reset_token(&req.db(), user_id).await?;
    crate::audit::events::by_user(&req, user_id, "password_reset_requested", json!({})).await?;

    let reset_url = format!(
        "{}://{}/reset-password?token={token}",
        data.protocol, data.domain
    );
    if send_token_email(
        &data,
        &req,
        &email.0,
        "emails/password-reset",
        "password_reset_email",
        &json!({ "reset_url": reset_url }),
    )
    .await
    .is_err()
    {
        let ctx =
            settings_context_in(&req.db(), user_id, json!({"error": "send_email_failed"})).await?;
        return Ok(req.render_tpl("settings", &ctx).await);
    }

    let ctx = settings_context_in(
        &req.db(),
        user_id,
        json!({"success": "password_reset_sent"}),
    )
    .await?;
    Ok(req.render_tpl("settings", &ctx).await)
}

/// Permanently deletes the caller's own account. Apps with per-user assets
/// (uploaded files, ...) should override this route and clean those up
/// before deleting.
///
/// With tenancy (on the portal) the account of a tenant's only admin can't be
/// deleted: the tenant would be left without anyone to administer it.
async fn delete_account<R: Role>(req: HttpRequest, user: AuthUser<R>) -> AppResult {
    if let Some(error) = crate::tenancy::portal::deletion_refusal(&req, user.claims.sub).await? {
        // The sentence itself: the settings page looks errors up in
        // `t.errors`, which has no tenancy texts.
        let message = crate::tenancy::text(&req, "errors", error);
        let ctx =
            settings_context_in(&req.db(), user.claims.sub, json!({ "error": message })).await?;
        return Ok(req.render_tpl("settings", &ctx).await);
    }
    crate::audit::events::by_user(&req, user.claims.sub, "account_deleted", json!({})).await?;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(user.claims.sub)
        .execute(&req.db())
        .await?;
    // A deleted user's outstanding tokens must stop working now, not when the
    // cached "no such user" lookup expires.
    crate::auth::invalidate_session_cache(user.claims.sub);
    Ok(see_other("/logout"))
}

// -------------------------------------------------------------- user admin

const USERS_PER_PAGE: i64 = 20;

/// `[{value, label}, ...]` for the role dropdowns.
fn role_options<R: Role>() -> Vec<serde_json::Value> {
    R::all()
        .iter()
        .map(|r| {
            let s = r.as_str();
            let mut label = s.to_string();
            if let Some(first) = label.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            json!({ "value": s, "label": label })
        })
        .collect()
}

#[derive(Deserialize, Default)]
pub(crate) struct UserSearchParams {
    search: Option<String>,
    filter_role: Option<String>,
    page: Option<i64>,
}

async fn users_list<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    query: web::Query<UserSearchParams>,
) -> AppResult {
    render_users(&req, &user, &query, json!({})).await
}

/// The `users` page on the request's database, `extra` merged into its
/// context (a tenant adds its invitations).
pub(crate) async fn render_users<R: Role>(
    req: &HttpRequest,
    user: &AuthUser<R>,
    query: &UserSearchParams,
    extra: serde_json::Value,
) -> AppResult {
    user.require_permission("users.read")?;
    let db = req.db();

    let page = query.page.unwrap_or(1).max(1);
    let search = query.search.as_deref().unwrap_or("").trim().to_string();
    let filter_role = query
        .filter_role
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let pattern = format!("%{}%", fse_orm::escape_like(&search));

    let (total,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM users \
         WHERE email LIKE ? ESCAPE '\\' AND (? = '' OR role = ?)",
    )
    .bind(&pattern)
    .bind(&filter_role)
    .bind(&filter_role)
    .fetch_one(&db)
    .await?;

    let rows: Vec<(i64, String, String, chrono::NaiveDateTime)> = sqlx::query_as(
        "SELECT id, email, role, created_at FROM users \
         WHERE email LIKE ? ESCAPE '\\' AND (? = '' OR role = ?) \
         ORDER BY created_at DESC LIMIT ? OFFSET ?",
    )
    .bind(&pattern)
    .bind(&filter_role)
    .bind(&filter_role)
    .bind(USERS_PER_PAGE)
    .bind((page - 1).saturating_mul(USERS_PER_PAGE))
    .fetch_all(&db)
    .await?;

    let rows: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(id, email, role, created_at)| {
            json!({
                "id": id,
                "email": email,
                "role": role,
                "created_at": created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                "link": format!("/users/{id}"),
                "delete_url": format!("/users/{id}"),
            })
        })
        .collect();

    let total_pages = ((total + USERS_PER_PAGE - 1) / USERS_PER_PAGE).max(1);
    let mut ctx = json!({
        "rows": rows,
        "search": search,
        "filter_role": filter_role,
        "roles": role_options::<R>(),
        "page": page,
        "total_pages": total_pages,
        "total_count": total,
        "per_page": USERS_PER_PAGE,
    });
    if let (Some(obj), Some(extra)) = (ctx.as_object_mut(), extra.as_object()) {
        obj.extend(extra.clone());
    }
    Ok(req.render_tpl("users", &ctx).await)
}

pub(crate) async fn user_detail<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    path: web::Path<i64>,
) -> AppResult {
    user.require_permission("users.read")?;

    let (id, email, role): (i64, String, String) =
        sqlx::query_as("SELECT id, email, role FROM users WHERE id = ?")
            .bind(*path)
            .fetch_optional(&req.db())
            .await?
            .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    Ok(req
        .render_tpl(
            "user",
            &json!({
                "id": id,
                "email": email,
                "role": role,
                "roles": role_options::<R>(),
            }),
        )
        .await)
}

/// Loads the target user's role, for the escalation guards. A stored name no
/// role has is the no-access role, as everywhere else it is read.
pub(crate) async fn target_role<R: Role>(
    db: &sqlx::SqlitePool,
    user_id: i64,
) -> Result<R, AppError> {
    let (role,): (String,) = sqlx::query_as("SELECT role FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;
    Ok(R::from_role_str(&role))
}

#[derive(Deserialize)]
pub(crate) struct UserUpdateForm {
    role: String,
}

/// Changes a user's role.
///
/// `users.write` lets an account manage others, never outgrow itself: the
/// actor may only assign a role whose permissions it holds itself (an admin
/// holds all), may not change its own role, and may not touch an account whose
/// current role carries a permission it lacks. Without that, a `users.write`
/// holder could hand itself — or an accomplice — any role short of admin,
/// `admin_settings.write` included.
pub(crate) async fn user_update<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    path: web::Path<i64>,
    form: web::Form<UserUpdateForm>,
) -> AppResult {
    user.require_permission("users.write")?;
    let user_id = *path;

    // Only accept input that names a real role, and store the canonical
    // value; a typo would otherwise silently map to the no-access role.
    let Some(new_role) = R::try_from_role_str(&form.role) else {
        return Err(AppError::BadRequest("Unknown role".to_string()));
    };

    let actor = &user.claims.role;
    // Not even an admin: demoting oneself is how an app loses its last admin.
    if user_id == user.claims.sub {
        return Err(AppError::NoAuth);
    }
    let old_role = target_role::<R>(&req.db(), user_id).await?;
    if !new_role.is_covered_by(actor) || !old_role.is_covered_by(actor) {
        return Err(AppError::NoAuth);
    }

    // Role change invalidates the target user's existing sessions.
    sqlx::query("UPDATE users SET role = ?, sessions_valid_after = ? WHERE id = ?")
        .bind(new_role.as_str())
        .bind(chrono::Utc::now().timestamp())
        .bind(user_id)
        .execute(&req.db())
        .await?;
    crate::auth::invalidate_session_cache(user_id);
    if old_role.as_str() != new_role.as_str() {
        crate::audit::events::about_user(
            &req,
            user.claims.sub,
            user_id,
            "access_changed",
            json!({ "old": old_role.as_str(), "new": new_role.as_str() }),
        )
        .await?;
    }

    Ok(HttpResponse::Found()
        .append_header((LOCATION, "/users"))
        .finish())
}

async fn user_delete<R: Role>(
    req: HttpRequest,
    user: AuthUser<R>,
    path: web::Path<i64>,
) -> AppResult {
    user.require_permission("users.write")?;
    let user_id = *path;

    // Same guard as `user_update`: only an account whose role carries nothing
    // the actor lacks can be removed by it.
    if !target_role::<R>(&req.db(), user_id)
        .await?
        .is_covered_by(&user.claims.role)
    {
        return Err(AppError::NoAuth);
    }

    let email: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&req.db())
        .await?;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(user_id)
        .execute(&req.db())
        .await?;
    crate::auth::invalidate_session_cache(user_id);
    crate::audit::events::about_user(
        &req,
        user.claims.sub,
        user_id,
        "user_deleted",
        json!({ "email": email }),
    )
    .await?;
    Ok(HttpResponse::Ok().finish())
}
