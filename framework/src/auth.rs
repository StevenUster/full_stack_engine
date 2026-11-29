use crate::structs::Role;
use actix_web::{
    Error, FromRequest, HttpRequest, HttpResponse, dev::Payload, http::header::LOCATION,
};
use argon2::Config;
use base64::Engine as _;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::{RngCore, rng};

use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Passwords
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Hashes `password` with Argon2 and a fresh random 16-byte salt.
///
/// **Blocking**: tens of milliseconds of CPU and 19 MiB of memory (Argon2id,
/// m=19456 KiB, t=2). In a request handler or any other async code use
/// [`hash_password_async`], which runs this on the blocking pool — called
/// inline it stalls every other connection of the actix worker for as long.
/// This one is for synchronous code: the `--hash-password` CLI flag, a
/// build script, a test.
///
/// # Errors
///
/// Returns [`argon2::Error`] if hashing fails (e.g. invalid parameters).
pub fn hash_password(password: &str) -> Result<String, argon2::Error> {
    let mut salt = vec![0u8; 16];
    rng().fill_bytes(&mut salt);

    let config = Config::default();
    let hash = argon2::hash_encoded(password.as_bytes(), &salt, &config)?;

    Ok(hash)
}

/// Whether `password` matches the Argon2 `hash`. A malformed hash is `false`.
///
/// **Blocking**, as [`hash_password`] — async code uses
/// [`verify_password_async`].
#[must_use]
pub fn verify_password(password: &str, hash: &str) -> bool {
    argon2::verify_encoded(hash, password.as_bytes()).unwrap_or_default()
}

/// Why [`hash_password_async`] produced no hash.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PasswordHashError {
    #[error("Argon2 failed to hash the password")]
    Argon2(#[from] argon2::Error),
    /// The blocking task did not finish — the runtime is shutting down, or the
    /// task panicked.
    #[error("the password hashing task did not complete")]
    Task(#[from] tokio::task::JoinError),
    /// Cannot happen while the process runs (the limiter is never closed);
    /// an error rather than a panic all the same.
    #[error("the password hashing limiter is closed")]
    Limiter(#[from] tokio::sync::AcquireError),
}

/// [`hash_password`] off the async worker: on Tokio's blocking pool, at most
/// [`MAX_CONCURRENT_HASHES`] at a time process-wide. Use this in handlers, cron
/// jobs and startup hooks — anything `async`.
///
/// Works on every Tokio runtime (an actix worker, a cron job's task, a
/// `#[tokio::main]`); outside one it hashes inline.
///
/// # Errors
///
/// [`PasswordHashError`]: Argon2's own error, or the blocking task not
/// completing.
pub async fn hash_password_async(password: &str) -> Result<String, PasswordHashError> {
    let password = password.to_owned();
    Ok(off_the_worker(move || hash_password(&password)).await??)
}

/// [`verify_password`] off the async worker, like [`hash_password_async`].
///
/// Fails closed: if the check cannot run at all (the runtime is shutting
/// down), the answer is `false` and the cause is logged.
pub async fn verify_password_async(password: &str, hash: &str) -> bool {
    let (password, hash) = (password.to_owned(), hash.to_owned());
    match off_the_worker(move || verify_password(&password, &hash)).await {
        Ok(matches) => matches,
        Err(err) => {
            tracing::error!(error = %err, "password verification did not run");
            false
        }
    }
}

/// The most Argon2 computations that run at once, however many cores the
/// host has (the bound is `min(cores, this)`).
///
/// Argon2 is CPU-bound and memory-hard by design: more hashes than cores run
/// no sooner, they only stack 19 MiB each and crowd the blocking pool that
/// file I/O shares. Four keeps a login burst at ~76 MiB on any host; extra
/// requests wait their turn without holding a worker thread.
pub const MAX_CONCURRENT_HASHES: usize = 4;

fn hash_permits() -> &'static tokio::sync::Semaphore {
    static PERMITS: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        tokio::sync::Semaphore::new(cores.clamp(1, MAX_CONCURRENT_HASHES))
    })
}

/// Runs `work` on the current Tokio runtime's blocking pool, holding one of
/// the [`hash_permits`] for as long as it runs.
///
/// The permit moves into the blocking task, so it is released when the work
/// ends — not when the caller stops waiting. An actix handler is dropped when
/// its client disconnects; releasing the permit then would let the bound be
/// exceeded by every login whose browser gave up.
async fn off_the_worker<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, PasswordHashError> {
    let permit = hash_permits().acquire().await?;
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        Ok(runtime
            .spawn_blocking(move || {
                let _permit = permit;
                work()
            })
            .await?)
    } else {
        // No Tokio runtime to hand the work to (a plain executor): inline.
        let out = work();
        drop(permit);
        Ok(out)
    }
}

#[derive(Debug, Error)]
pub enum JwtError {
    #[error("JWT_SECRET not set")]
    SecretNotSet,
    #[error("Error calculating expiration time: {0}")]
    ExpirationError(#[from] std::time::SystemTimeError),
    #[error("Error encoding the JWT")]
    JwtEncodingError,
    #[error("Error decoding the JWT")]
    JwtDecodingError,
    #[error("JWT has expired")]
    JwtExpired,
    #[error("Token not found in request")]
    TokenNotFound,
    #[error("Unauthorized access")]
    Unauthorized,
}

#[derive(Debug)]
pub enum AuthError {
    Redirect(HttpResponse),
    Other(Error),
}

impl From<JwtError> for AuthError {
    fn from(err: JwtError) -> Self {
        match err {
            JwtError::TokenNotFound
            | JwtError::JwtExpired
            | JwtError::JwtDecodingError
            | JwtError::Unauthorized => AuthError::Redirect(
                HttpResponse::Found()
                    .append_header((LOCATION, "/login"))
                    .finish(),
            ),
            _ => AuthError::Other(actix_web::error::ErrorInternalServerError(err.to_string())),
        }
    }
}

impl From<AuthError> for Error {
    fn from(err: AuthError) -> Error {
        match err {
            AuthError::Redirect(response) => {
                actix_web::error::InternalError::from_response("Authentication required", response)
                    .into()
            }
            AuthError::Other(err) => err,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
#[serde(bound(deserialize = "R: Role"))]
pub struct Claims<R: Role> {
    pub sub: i64,
    pub role: R,
    /// Expiry (unix seconds).
    pub exp: u64,
    /// Issued-at (unix seconds). Compared against the user's
    /// `sessions_valid_after` column so sessions can be revoked server-side.
    /// Defaults to 0 for tokens minted before this field existed.
    #[serde(default)]
    pub iat: u64,
}

/// Creates a signed JWT for `user`, valid for one hour.
///
/// # Errors
///
/// Returns [`JwtError`] if the system clock is before the unix epoch or the
/// token can't be encoded.
pub fn create_jwt<R: Role>(
    user: &crate::structs::User<R>,
    secret: &str,
) -> Result<String, JwtError> {
    create_session_jwt(user.id, &user.role, secret)
}

/// Signs a session JWT for `user_id` with `role`, valid for one hour — the
/// same token [`create_jwt`] makes, without needing a full `User`.
///
/// # Errors
///
/// As [`create_jwt`].
pub fn create_session_jwt<R: Role>(
    user_id: i64,
    role: &R,
    secret: &str,
) -> Result<String, JwtError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(JwtError::ExpirationError)?
        .as_secs();
    let claims = Claims {
        sub: user_id,
        role: role.clone(),
        exp: now + 3600,
        iat: now,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|_| JwtError::JwtEncodingError)
}

/// A tenant session's JWT (see [`crate::tenancy`]): the usual claims plus
/// `aud` (`t:<tenant id>`, so the token is refused on every other site) and
/// `acc` (the portal account behind it, whose own revocation ends it too).
/// Decoded as [`Claims`], which ignores the two extra fields.
#[derive(serde::Serialize)]
struct TenantSessionClaims<'a, R: Role> {
    sub: i64,
    role: &'a R,
    exp: u64,
    iat: u64,
    aud: String,
    acc: i64,
}

/// What a session token says, including the account of a tenant session.
#[derive(serde::Deserialize)]
#[serde(bound(deserialize = "R: Role"))]
struct SessionToken<R: Role> {
    sub: i64,
    role: R,
    exp: u64,
    #[serde(default)]
    iat: u64,
    #[serde(default)]
    acc: Option<i64>,
}

/// Signs a tenant session for profile `user_id` of tenant `tenant_id`,
/// belonging to portal account `account_id`, valid for one hour.
pub(crate) fn create_tenant_session_jwt<R: Role>(
    user_id: i64,
    role: &R,
    tenant_id: i64,
    account_id: i64,
    secret: &str,
) -> Result<String, JwtError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(JwtError::ExpirationError)?
        .as_secs();
    let claims = TenantSessionClaims {
        sub: user_id,
        role,
        exp: now + 3600,
        iat: now,
        aud: crate::tenancy::audience(tenant_id),
        acc: account_id,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|_| JwtError::JwtEncodingError)
}

/// The session cookie's name. `token`, except in an app with tenancy outside
/// development: there it is `__Host-token`, which a browser only accepts
/// from the exact host, over HTTPS, for `/` — so a page on one subdomain
/// can't plant a session cookie that another subdomain would read.
fn cookie_name(with_tenancy: bool, env: crate::Env) -> &'static str {
    if with_tenancy && env != crate::Env::Dev {
        "__Host-token"
    } else {
        "token"
    }
}

/// The session cookie carrying `jwt`: `HttpOnly`, `SameSite=Strict` (the
/// framework's CSRF defence — a cross-site form never carries it), `Secure`
/// outside development, one hour. The only way app code should set the
/// `token` cookie (in an app with tenancy: [`session_cookie_in`]).
#[must_use]
pub fn token_cookie(data: &crate::AppData, jwt: String) -> actix_web::cookie::Cookie<'static> {
    build_token_cookie(cookie_name(false, data.env), data.env, jwt)
}

/// [`token_cookie`] under the request's cookie name.
pub(crate) fn token_cookie_for(
    req: &HttpRequest,
    data: &crate::AppData,
    jwt: String,
) -> actix_web::cookie::Cookie<'static> {
    let with_tenancy = crate::tenancy::site(req).is_some();
    build_token_cookie(cookie_name(with_tenancy, data.env), data.env, jwt)
}

fn build_token_cookie(
    name: &'static str,
    env: crate::Env,
    jwt: String,
) -> actix_web::cookie::Cookie<'static> {
    actix_web::cookie::Cookie::build(name, jwt)
        .path("/")
        .same_site(actix_web::cookie::SameSite::Strict)
        .secure(env != crate::Env::Dev)
        .max_age(actix_web::cookie::time::Duration::hours(1))
        .http_only(true)
        .finish()
}

/// A fresh session cookie for `user_id` with `role` — e.g. after an app flow
/// changed the user's role and the token must say so:
///
/// ```ignore
/// Ok(HttpResponse::SeeOther()
///     .append_header((LOCATION, "/"))
///     .cookie(auth::session_cookie(&data, user.id, &AppRole::Runner)?)
///     .finish())
/// ```
///
/// # Errors
///
/// As [`create_jwt`].
pub fn session_cookie<R: Role>(
    data: &crate::AppData,
    user_id: i64,
    role: &R,
) -> Result<actix_web::cookie::Cookie<'static>, JwtError> {
    Ok(token_cookie(
        data,
        create_session_jwt(user_id, role, data.jwt_secret())?,
    ))
}

/// A fresh session cookie for the request's site — [`session_cookie`] for an
/// app that may run with tenancy: on a tenant host the token is bound to the
/// tenant and to the member's portal account, elsewhere it is the plain one.
///
/// # Errors
///
/// When `user_id` is no member of the request's tenant; JWT or database
/// failures.
pub async fn session_cookie_in<R: Role>(
    req: &HttpRequest,
    user_id: i64,
    role: &R,
) -> crate::error::AppResult<actix_web::cookie::Cookie<'static>> {
    let data = req
        .app_data::<actix_web::web::Data<crate::AppData>>()
        .ok_or_else(|| crate::error::AppError::Internal("AppData missing".into()))?;
    let jwt = match crate::tenancy::site(req) {
        Some(crate::tenancy::Site::Tenant(tenant)) => {
            let account =
                crate::tenancy::platform::profile_account(&tenant.platform, tenant.id, user_id)
                    .await?
                    .ok_or_else(|| crate::error::AppError::NotFound("no such member".into()))?;
            create_tenant_session_jwt(user_id, role, tenant.id, account, data.jwt_secret())
        }
        _ => create_session_jwt(user_id, role, data.jwt_secret()),
    }
    .map_err(|e| crate::error::AppError::Internal(format!("JWT creation error: {e}")))?;
    Ok(token_cookie_for(req, data, jwt))
}

/// The cookie that ends a session (empty, expired, same attributes).
#[must_use]
pub fn logout_cookie(data: &crate::AppData) -> actix_web::cookie::Cookie<'static> {
    let mut cookie = token_cookie(data, String::new());
    cookie.set_max_age(actix_web::cookie::time::Duration::seconds(0));
    cookie
}

/// [`logout_cookie`] under the request's cookie name.
pub(crate) fn logout_cookie_for(
    req: &HttpRequest,
    data: &crate::AppData,
) -> actix_web::cookie::Cookie<'static> {
    let mut cookie = token_cookie_for(req, data, String::new());
    cookie.set_max_age(actix_web::cookie::time::Duration::seconds(0));
    cookie
}

/// Reads and validates the JWT from the request's session cookie.
///
/// With tenancy the token must belong to the request's site: a tenant's
/// sessions carry that tenant as their audience and are refused everywhere
/// else, and the portal refuses every token that names an audience.
///
/// # Errors
///
/// Returns [`JwtError`] if the cookie is missing or the token is invalid,
/// expired, or for another site.
pub fn read_jwt<R: Role>(req: &HttpRequest) -> Result<Claims<R>, JwtError> {
    read_session::<R>(req).map(|(claims, _)| claims)
}

/// [`read_jwt`] plus, for a tenant session, the portal account behind it.
pub(crate) fn read_session<R: Role>(
    req: &HttpRequest,
) -> Result<(Claims<R>, Option<i64>), JwtError> {
    let (token, for_tenant) = decode_session::<SessionToken<R>>(req)?;
    // A tenant session without its account could outlive a revocation in
    // the portal; none is ever minted, so one is refused.
    if for_tenant && token.acc.is_none() {
        return Err(JwtError::JwtDecodingError);
    }
    Ok((
        Claims {
            sub: token.sub,
            role: token.role,
            exp: token.exp,
            iat: token.iat,
        },
        token.acc,
    ))
}

/// Whether the request carries a valid session token for its site, whatever
/// its role — for deciding which error page to show. Nothing else trusts it:
/// it neither checks the role nor whether the session was revoked.
pub(crate) fn has_session(req: &HttpRequest) -> bool {
    decode_session::<serde::de::IgnoredAny>(req).is_ok()
}

/// Decodes the request's session cookie into `T`, validating signature,
/// expiry and — with tenancy — the site: without an expected audience (no
/// tenancy, or the portal) jsonwebtoken refuses any token that carries one,
/// so a tenant's token can't sign in there; on a tenant host the audience is
/// required and must be its own. Also returns whether it was a tenant's.
fn decode_session<T: serde::de::DeserializeOwned>(
    req: &HttpRequest,
) -> Result<(T, bool), JwtError> {
    let data = req
        .app_data::<actix_web::web::Data<crate::AppData>>()
        .ok_or(JwtError::SecretNotSet)?;
    let site = crate::tenancy::site(req);
    let token = req
        .cookie(cookie_name(site.is_some(), data.env))
        .ok_or(JwtError::TokenNotFound)?
        .value()
        .to_string();

    let decoding_key = DecodingKey::from_secret(data.jwt_secret().as_bytes());
    let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
    let audience = site.as_ref().and_then(crate::tenancy::Site::audience);
    if let Some(audience) = &audience {
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "aud"]);
    }

    let claims = decode::<T>(&token, &decoding_key, &validation)
        .map_err(|e| match e.kind() {
            jsonwebtoken::errors::ErrorKind::ExpiredSignature => JwtError::JwtExpired,
            _ => JwtError::JwtDecodingError,
        })?
        .claims;
    Ok((claims, audience.is_some()))
}

/// The request's key in the session cache: its tenant's id, 0 otherwise.
pub(crate) fn site_key(req: &HttpRequest) -> u64 {
    crate::tenancy::site(req).map_or(0, |site| site.cache_key())
}

/// How long a user's session-revocation cutoff is trusted without re-reading
/// it.
///
/// The window is the cost of the cache — but only for writes that bypass
/// [`invalidate_session_cache`]: every framework revocation (logout, password
/// reset, email change, role change, account deletion) drops the entry, and a
/// lookup racing one cannot put the old value back (see [`SessionCache`]).
/// Five seconds collapses a per-request database round-trip into one read per
/// user per five seconds.
const SESSION_CUTOFF_TTL: Duration = Duration::from_secs(5);

/// Cached `users.sessions_valid_after` values. `None` means "no such user",
/// which is cached too — otherwise a flood of tokens for deleted users would
/// hit the database on every request.
///
/// # Why a generation counter
///
/// A lookup reads the database and *then* caches what it read. Without a
/// guard, one that read the old cutoff just before a revocation could cache it
/// just after the revocation dropped the entry — and the revoked tokens would
/// work for another [`SESSION_CUTOFF_TTL`]. So every invalidation bumps
/// `generation`, a lookup notes the generation before its read, and it caches
/// only if no invalidation happened since. The check and the insert share a
/// lock with the bump-and-drop, so neither can slip between the other's
/// halves.
///
/// One counter for all users, not one each: a revocation can only make a
/// concurrent lookup for someone else skip caching (one more read later),
/// never cache something stale, and it needs no per-user bookkeeping to bound.
///
/// # Why the key has a site
///
/// With tenancy every tenant has its own `users` table, so user 5 of one
/// tenant is not user 5 of another: entries are keyed `(site, user_id)` —
/// site 0 is the app's only database (no tenancy) or the platform database,
/// a tenant's id otherwise. An invalidation drops the user id on *every*
/// site, which over-invalidates (one more read) but never under-invalidates,
/// and keeps [`invalidate_session_cache`] correct for callers that don't
/// know which site they changed.
struct SessionCache {
    entries: moka::sync::Cache<(u64, i64), Option<i64>>,
    generation: Mutex<u64>,
}

impl SessionCache {
    /// The generation to hand back to [`SessionCache::store_if_current`].
    fn generation(&self) -> u64 {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Caches `cutoff` unless an invalidation happened since `seen` was read —
    /// in which case `cutoff` may predate a revocation and is left uncached.
    fn store_if_current(&self, key: (u64, i64), cutoff: Option<i64>, seen: u64) {
        let generation = self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *generation == seen {
            self.entries.insert(key, cutoff);
        }
    }

    fn invalidate(&self, user_id: i64) {
        let mut generation = self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
        // moka guarantees `get` no longer returns a matching entry once this
        // returns, even though the entries themselves are evicted lazily.
        if let Err(err) = self
            .entries
            .invalidate_entries_if(move |(_, id), _| *id == user_id)
        {
            // Unreachable: the cache is built with invalidation closures.
            // Fall back to clearing everything rather than serving a stale
            // cutoff.
            tracing::error!(error = %err, "session cache invalidation failed; clearing it");
            self.entries.invalidate_all();
        }
    }
}

fn session_cache() -> &'static SessionCache {
    static CACHE: OnceLock<SessionCache> = OnceLock::new();
    CACHE.get_or_init(|| SessionCache {
        entries: moka::sync::Cache::builder()
            .max_capacity(10_000)
            .time_to_live(SESSION_CUTOFF_TTL)
            .support_invalidation_closures()
            .build(),
        generation: Mutex::new(0),
    })
}

/// Drops a user's cached cutoff so their next request re-reads it — the
/// user id's entry on every site, with tenancy (see [`SessionCache`]).
///
/// # Invariant
///
/// **Every write to `users.sessions_valid_after`, and every deletion of a user,
/// must be followed by this call** — after the write, not before. Otherwise
/// the revocation does not take effect until the cache entry expires, and "log
/// out everywhere" silently becomes "log out everywhere within
/// `SESSION_CUTOFF_TTL`" — a security guarantee quietly downgraded to a
/// performance trade-off. A lookup that was already in flight cannot undo it:
/// every invalidation bumps a generation counter, and a lookup only caches
/// what it read if no invalidation happened since it started.
///
/// Prefer [`revoke_sessions`], which does both halves and cannot be
/// half-called. This is public for the cases that must bump the column as part
/// of a larger atomic statement (consuming a password-reset token, for
/// instance), where splitting the write would be worse than calling this
/// explicitly.
pub fn invalidate_session_cache(user_id: i64) {
    session_cache().invalidate(user_id);
}

/// Revokes every outstanding session for `user_id`, effective immediately.
///
/// The single entry point worth using: it stamps `sessions_valid_after` *and*
/// drops the cached cutoff, so there is no way to do one without the other.
/// It is a per-user cutoff, so it ends the user's sessions on every device —
/// there is no per-session revocation.
///
/// # Errors
///
/// Returns the database error if the update fails. The cache is left alone in
/// that case, which is the safe direction — the old cutoff is still the truth.
pub async fn revoke_sessions(db: &sqlx::SqlitePool, user_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE users SET sessions_valid_after = ? WHERE id = ?")
        .bind(chrono::Utc::now().timestamp())
        .bind(user_id)
        .execute(db)
        .await?;
    invalidate_session_cache(user_id);
    Ok(())
}

/// The user's session cutoff on `site` (the cache key: 0 for the app's only
/// database or the platform's, a tenant's id otherwise), from cache when
/// fresh.
///
/// # Errors
///
/// Returns the database error if the lookup fails. A failure is *not* cached.
async fn session_cutoff(
    db: &sqlx::SqlitePool,
    site: u64,
    user_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    let cache = session_cache();
    if let Some(cached) = cache.entries.get(&(site, user_id)) {
        return Ok(cached);
    }
    // Noted *before* the read: an invalidation after this point may have
    // committed a newer cutoff than the one about to be read.
    let seen = cache.generation();
    let cutoff: Option<i64> =
        sqlx::query_scalar("SELECT sessions_valid_after FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    cache.store_if_current((site, user_id), cutoff, seen);
    Ok(cutoff)
}

/// Whether a token for `user_id` issued at `iat` is still accepted: the user
/// exists and the token postdates their `sessions_valid_after` cutoff.
///
/// Strictly greater, not `>=`. Both `iat` and the cutoff are whole seconds,
/// and revocation stamps the cutoff with the current second — so `>=`
/// accepted every token minted during that same second, meaning a stolen token
/// issued in the same second as a password reset survived it. `>` revokes the
/// cutoff second entirely: the cost is that a token minted in that same second
/// is rejected even if it was issued just after the revocation, which fails
/// closed rather than open. A negative cutoff (shouldn't happen, but the
/// column is signed) is treated as "no cutoff".
pub(crate) async fn session_is_current(
    db: &sqlx::SqlitePool,
    site: u64,
    user_id: i64,
    iat: u64,
) -> Result<bool, sqlx::Error> {
    Ok(session_cutoff(db, site, user_id)
        .await?
        .is_some_and(|cutoff| iat > u64::try_from(cutoff).unwrap_or(0)))
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Single-use tokens
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// How long a single-use email token (password reset, email verification,
/// email change) is valid after it is issued.
pub const TOKEN_TTL_HOURS: i64 = 24;

/// When a token issued now expires.
pub(crate) fn token_expiry() -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc() + chrono::Duration::hours(TOKEN_TTL_HOURS)
}

/// The form a single-use token is stored in: its SHA-256, hex-encoded.
///
/// The database never holds a working link — only this hash of the token the
/// link carries — so a leaked database or backup cannot reset a password,
/// verify an address or take over an account. A token is looked up by hashing
/// what was presented and comparing hashes.
///
/// A plain, fast hash is enough here, unlike for passwords: the tokens are
/// 256 random bits, so there is no dictionary to try and nothing for a slow
/// hash or a salt to protect.
#[must_use]
pub fn hash_token(raw: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A fresh single-use token: `(raw, hash)` — 256 random bits, URL-safe
/// base64 for the link, [`hash_token`] of it for the database.
pub(crate) fn new_single_use_token() -> (String, String) {
    let mut bytes = [0u8; 32];
    rng().fill_bytes(&mut bytes);
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let hash = hash_token(&raw);
    (raw, hash)
}

/// Issues a password-reset token for `user_id` and returns the raw token to
/// put in the link (`{base_url}/reset-password?token={raw}`): the auth
/// module's `/reset-password` consumes it, once, within [`TOKEN_TTL_HOURS`].
///
/// The database keeps only [`hash_token`] of it, plus the expiry. Use this
/// instead of writing `users.reset_token` yourself — e.g. to send a
/// "set your password" link to an account an app created on someone's
/// behalf. A raw value written to the column matches no link. Issuing a new
/// token replaces the previous one, which stops working.
///
/// # Errors
///
/// [`crate::error::AppError::NotFound`] when there is no such user; database
/// errors.
pub async fn issue_reset_token(
    db: &sqlx::SqlitePool,
    user_id: i64,
) -> crate::error::AppResult<String> {
    let (raw, hash) = new_single_use_token();
    let updated =
        sqlx::query("UPDATE users SET reset_token = ?, reset_token_expires_at = ? WHERE id = ?")
            .bind(&hash)
            .bind(token_expiry())
            .bind(user_id)
            .execute(db)
            .await?
            .rows_affected();
    if updated == 0 {
        return Err(crate::error::AppError::NotFound(
            "User not found".to_string(),
        ));
    }
    Ok(raw)
}

/// The signed-in user of a request, with the app's role type — a valid,
/// unrevoked session, or the 401 page. With a grants loader it also carries
/// the user's grants (see [`crate::grants`]).
#[derive(Debug)]
pub struct AuthUser<R: Role> {
    pub claims: Claims<R>,
    grants: Option<std::sync::Arc<crate::grants::Grants>>,
}

impl<R: Role> AuthUser<R> {
    /// # Errors
    ///
    /// Returns [`crate::error::AppError::NoAuth`] if the user is not an admin.
    pub fn require_admin(&self) -> Result<(), crate::error::AppError> {
        if self.claims.role.is_admin() {
            Ok(())
        } else {
            Err(crate::error::AppError::NoAuth)
        }
    }

    /// Whether the user holds `permission` — through the role, or through a
    /// grant anywhere. Which rows a grant reaches is a separate question:
    /// see [`crate::models::CurrentUser::allowed_ids`].
    #[must_use]
    pub fn has_permission(&self, permission: &str) -> bool {
        self.claims.role.has_permission(permission)
            || self.grants.as_ref().is_some_and(|g| g.has(permission))
    }

    /// # Errors
    ///
    /// Returns [`crate::error::AppError::NoAuth`] if the user lacks
    /// `permission` ([`AuthUser::has_permission`]).
    pub fn require_permission(&self, permission: &str) -> Result<(), crate::error::AppError> {
        if self.has_permission(permission) {
            Ok(())
        } else {
            Err(crate::error::AppError::NoAuth)
        }
    }

    /// The user as model code sees it — with the grants, so `delete_as`,
    /// `allowed_ids` and hooks called from a handler see what the generated
    /// routes see.
    #[must_use]
    pub fn current(&self) -> crate::models::CurrentUser {
        let user = crate::models::CurrentUser::from_claims(&self.claims);
        match &self.grants {
            Some(grants) => user.with_grants(grants.clone()),
            None => user,
        }
    }
}

impl<R: Role> FromRequest for AuthUser<R> {
    type Error = Error;
    type Future = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self, Self::Error>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let req = req.clone();
        Box::pin(async move {
            let (claims, account) = read_session::<R>(&req)
                .map_err(AuthError::from)
                .map_err(Error::from)?;
            check_session(&req, claims.sub, claims.iat, account).await?;
            let grants =
                crate::grants::for_request(&req, &crate::models::CurrentUser::from_claims(&claims))
                    .await?;
            Ok(AuthUser { claims, grants })
        })
    }
}

/// Server-side session revocation: a token is only accepted if the user
/// still exists and the token was issued after the user's
/// `sessions_valid_after` cutoff. Bumping that column (on role change,
/// password reset, ...) or deleting the user therefore invalidates
/// outstanding tokens immediately, instead of waiting for `exp`.
///
/// With tenancy the user is looked up in the request's site's database, and
/// a tenant session must also postdate its portal account's cutoff — so
/// logging out of the portal, resetting the password, changing the email or
/// deleting the account ends every tenant session at once.
async fn check_session(
    req: &HttpRequest,
    user_id: i64,
    iat: u64,
    account: Option<i64>,
) -> Result<(), Error> {
    let data = req
        .app_data::<actix_web::web::Data<crate::AppData>>()
        .ok_or_else(|| Error::from(AuthError::from(JwtError::SecretNotSet)))?;
    let site = crate::tenancy::site(req);
    let (db, key) = match &site {
        Some(site) => (site.db().clone(), site.cache_key()),
        None => (data.db.clone(), 0),
    };

    // Cached for `SESSION_CUTOFF_TTL`; this used to be a database
    // round-trip on every authenticated request.
    let mut current = session_is_current(&db, key, user_id, iat)
        .await
        .map_err(actix_web::error::ErrorInternalServerError)?;
    if current && let Some(crate::tenancy::Site::Tenant(tenant)) = &site {
        current = match account {
            Some(account) => session_is_current(&tenant.platform, 0, account, iat)
                .await
                .map_err(actix_web::error::ErrorInternalServerError)?,
            None => false,
        };
    }
    if current {
        Ok(())
    } else {
        Err(Error::from(AuthError::from(JwtError::Unauthorized)))
    }
}

/// Reads the session's user without naming the app's role type — the
/// app's role is known only to `FrameworkApp::models::<R>()`, which puts a
/// [`UserReader`] for it in the app data. Returns the token's `iat` and, for
/// a tenant session, its portal account.
pub(crate) type ReadUserFn =
    fn(&HttpRequest) -> Result<(crate::models::CurrentUser, u64, Option<i64>), JwtError>;

/// The app's [`ReadUserFn`], in the app data (`None` when the app never
/// named its role type).
#[derive(Clone, Copy)]
pub(crate) struct UserReader(pub(crate) Option<ReadUserFn>);

pub(crate) fn read_current_user<R: Role>(
    req: &HttpRequest,
) -> Result<(crate::models::CurrentUser, u64, Option<i64>), JwtError> {
    let (claims, account) = read_session::<R>(req)?;
    Ok((
        crate::models::CurrentUser::from_claims(&claims),
        claims.iat,
        account,
    ))
}

/// The signed-in user, for handlers that can't name the app's role type —
/// a module's routes. Same checks as [`AuthUser`] (valid token, session not
/// revoked); a visitor without one gets the 401 page. Take
/// `Option<CurrentUser>` where signing in is optional.
///
/// ```ignore
/// #[get("/contacts/export.csv")]
/// async fn export(user: CurrentUser, data: web::Data<AppData>) -> AppResult<HttpResponse> {
///     if !user.has_permission("contacts.read") {
///         return Err(AppError::NoAuth);
///     }
///     // ...
/// }
/// ```
impl FromRequest for crate::models::CurrentUser {
    type Error = Error;
    type Future = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self, Self::Error>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let req = req.clone();
        Box::pin(async move {
            let Some(read) = req.app_data::<UserReader>().and_then(|r| r.0) else {
                return Err(actix_web::error::ErrorInternalServerError(
                    "CurrentUser needs the app's role type: call FrameworkApp::models::<AppRole>()",
                ));
            };
            let (user, iat, account) = read(&req).map_err(AuthError::from).map_err(Error::from)?;
            check_session(&req, user.id(), iat, account).await?;
            Ok(match crate::grants::for_request(&req, &user).await? {
                Some(grants) => user.with_grants(grants),
                None => user,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structs::{DefaultRole, User};
    use actix_web::test::TestRequest;
    use actix_web::web;

    const SECRET: &str = "test-secret";

    fn test_user() -> User<DefaultRole> {
        User {
            id: 42,
            email: "user@example.com".to_string(),
            password: String::new(),
            role: DefaultRole::User,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc(),
            is_verified: true,
            verification_token: None,
        }
    }

    fn test_app_data(pool: sqlx::SqlitePool) -> web::Data<crate::AppData> {
        web::Data::new(crate::AppData {
            tera: tera::Tera::default(),
            db: pool,
            env: crate::Env::Prod,
            domain: "localhost".to_string(),
            protocol: "http".to_string(),
            config: std::sync::Arc::new(crate::testing::config(SECRET)),
            smtp_from: String::new(),
            email_verification_enabled: false,
            context_injector: None,
            locales: std::collections::HashMap::new(),
            locale_selector: crate::i18n::LocaleSelector::default(),
            themes: std::sync::Arc::default(),
        })
    }

    async fn memory_pool() -> sqlx::SqlitePool {
        // A single connection, because every `:memory:` connection is its own
        // database.
        sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
    }

    #[test]
    fn password_hashing_roundtrip() {
        let hash = hash_password("hunter2!").unwrap();
        assert!(verify_password("hunter2!", &hash));
        assert!(!verify_password("hunter3!", &hash));
        // Each hash gets a fresh random salt.
        assert_ne!(hash, hash_password("hunter2!").unwrap());
    }

    #[test]
    fn verify_password_rejects_garbage_hashes() {
        assert!(!verify_password("whatever", "not-a-real-hash"));
        assert!(!verify_password("whatever", ""));
    }

    #[actix_web::test]
    async fn jwt_roundtrip_and_tampering() {
        let jwt = create_jwt(&test_user(), SECRET).unwrap();
        let data = test_app_data(memory_pool().await);

        let req = TestRequest::default()
            .cookie(actix_web::cookie::Cookie::new("token", jwt.clone()))
            .app_data(data.clone())
            .to_http_request();
        let claims = read_jwt::<DefaultRole>(&req).unwrap();
        assert_eq!(claims.sub, 42);
        assert!(claims.exp > claims.iat);

        // Flipping anything in the token invalidates the signature.
        let mut tampered = jwt.clone();
        tampered.pop();
        let req = TestRequest::default()
            .cookie(actix_web::cookie::Cookie::new("token", tampered))
            .app_data(data.clone())
            .to_http_request();
        assert!(read_jwt::<DefaultRole>(&req).is_err());

        // No cookie at all.
        let req = TestRequest::default().app_data(data).to_http_request();
        assert!(matches!(
            read_jwt::<DefaultRole>(&req),
            Err(JwtError::TokenNotFound)
        ));
    }

    #[actix_web::test]
    async fn jwt_signed_with_other_secret_is_rejected() {
        let jwt = create_jwt(&test_user(), "some-other-secret").unwrap();
        let data = test_app_data(memory_pool().await);

        let req = TestRequest::default()
            .cookie(actix_web::cookie::Cookie::new("token", jwt))
            .app_data(data)
            .to_http_request();
        assert!(read_jwt::<DefaultRole>(&req).is_err());
    }

    #[actix_web::test]
    async fn auth_user_enforces_server_side_session_revocation() {
        use actix_web::FromRequest;

        let pool = memory_pool().await;
        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, sessions_valid_after INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (id, sessions_valid_after) VALUES (42, 0)")
            .execute(&pool)
            .await
            .unwrap();

        let data = test_app_data(pool.clone());
        let jwt = create_jwt(&test_user(), SECRET).unwrap();
        let req = || {
            TestRequest::default()
                .cookie(actix_web::cookie::Cookie::new("token", jwt.clone()))
                .app_data(data.clone())
                .to_http_request()
        };

        // Token issued after the cutoff: accepted.
        let user =
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .unwrap();
        assert_eq!(user.claims.sub, 42);

        // Bumping the cutoff past the token's iat revokes it — but only once
        // the cached cutoff is dropped, which is the invariant
        // `invalidate_session_cache` documents. Written out here rather than
        // hidden behind `revoke_sessions` because this is the path an app takes
        // when it bumps the column inside a larger statement.
        sqlx::query("UPDATE users SET sessions_valid_after = 9999999999 WHERE id = 42")
            .execute(&pool)
            .await
            .unwrap();
        invalidate_session_cache(42);
        assert!(
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .is_err()
        );

        // A deleted user's outstanding tokens are rejected too.
        sqlx::query("DELETE FROM users WHERE id = 42")
            .execute(&pool)
            .await
            .unwrap();
        invalidate_session_cache(42);
        assert!(
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .is_err()
        );
    }

    /// `revoke_sessions` is the pairing that cannot be half-done: one call
    /// both stamps the column and drops the cache, so a caller cannot get the
    /// database right and leave the revocation ineffective.
    #[actix_web::test]
    async fn revoke_sessions_takes_effect_without_a_second_call() {
        use actix_web::FromRequest;

        let pool = memory_pool().await;
        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, sessions_valid_after INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (id, sessions_valid_after) VALUES (7, 0)")
            .execute(&pool)
            .await
            .unwrap();

        let data = test_app_data(pool.clone());
        let mut user = test_user();
        user.id = 7;
        let jwt = create_jwt(&user, SECRET).unwrap();
        let req = || {
            TestRequest::default()
                .cookie(actix_web::cookie::Cookie::new("token", jwt.clone()))
                .app_data(data.clone())
                .to_http_request()
        };

        // Accepted, and the cutoff is now cached.
        assert!(
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .is_ok()
        );

        // One call, and the very next request is rejected — no waiting for the
        // cache to expire. Note the token here was minted in the same second as
        // the revocation: with the old `iat >= cutoff` comparison it would have
        // survived, which is the hole this asserts is closed.
        revoke_sessions(&pool, 7).await.unwrap();
        assert!(
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .is_err()
        );
    }

    /// The race the generation counter closes: a lookup reads the old cutoff,
    /// a revocation commits and drops the cache entry, and only then does the
    /// lookup get to cache what it read. Without the guard that put the old
    /// cutoff back and the revoked token worked for another five seconds.
    #[actix_web::test]
    async fn a_lookup_that_raced_a_revocation_cannot_cache_the_old_cutoff() {
        use actix_web::FromRequest;

        let pool = memory_pool().await;
        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, sessions_valid_after INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (id, sessions_valid_after) VALUES (4242, 0)")
            .execute(&pool)
            .await
            .unwrap();
        let data = test_app_data(pool.clone());
        let mut user = test_user();
        user.id = 4242;
        let jwt = create_jwt(&user, SECRET).unwrap();
        let req = || {
            TestRequest::default()
                .cookie(actix_web::cookie::Cookie::new("token", jwt.clone()))
                .app_data(data.clone())
                .to_http_request()
        };

        // The racing lookup, step by step: generation noted, old cutoff read...
        let cache = session_cache();
        let seen = cache.generation();
        let stale: Option<i64> =
            sqlx::query_scalar("SELECT sessions_valid_after FROM users WHERE id = 4242")
                .fetch_optional(&pool)
                .await
                .unwrap();
        // ...the revocation lands in between...
        revoke_sessions(&pool, 4242).await.unwrap();
        // ...and the lookup tries to cache what it read.
        cache.store_if_current((0, 4242), stale, seen);

        assert!(
            cache.entries.get(&(0, 4242)).is_none(),
            "a cutoff read before a revocation must not be cached after it"
        );
        assert!(
            AuthUser::<DefaultRole>::from_request(&req(), &mut actix_web::dev::Payload::None)
                .await
                .is_err(),
            "the revoked token must be rejected at once"
        );
    }

    /// With tenancy one user id exists once per tenant database, so the cache
    /// is keyed by site — and an invalidation, which callers make without
    /// naming a site, must drop the id on every site.
    #[test]
    fn invalidation_drops_a_user_id_on_every_site() {
        let cache = session_cache();
        let seen = cache.generation();
        for site in [0, 7, 8] {
            cache.store_if_current((site, 5151), Some(1), seen);
        }
        cache.store_if_current((7, 5152), Some(1), seen);
        assert_eq!(cache.entries.get(&(7, 5151)), Some(Some(1)));

        invalidate_session_cache(5151);
        for site in [0, 7, 8] {
            assert!(cache.entries.get(&(site, 5151)).is_none(), "site {site}");
        }
        // Another user's entry on the same site is left alone.
        assert_eq!(cache.entries.get(&(7, 5152)), Some(Some(1)));
    }

    #[actix_web::test]
    async fn async_hashing_roundtrips_on_an_actix_worker() {
        let hash = hash_password_async("hunter2!").await.unwrap();
        assert!(hash.starts_with("$argon2"));
        assert!(verify_password_async("hunter2!", &hash).await);
        assert!(!verify_password_async("hunter3!", &hash).await);
        // Same parameters as the blocking pair, so either verifies the other's.
        assert!(verify_password("hunter2!", &hash));
        assert!(verify_password_async("hunter2!", &hash_password("hunter2!").unwrap()).await);
        assert!(!verify_password_async("whatever", "not-a-real-hash").await);
    }

    #[test]
    fn async_hashing_works_from_a_plain_tokio_runtime_and_without_one() {
        // A cron job's task: Tokio, but no actix.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let hash = runtime.block_on(hash_password_async("cron")).unwrap();
        assert!(runtime.block_on(verify_password_async("cron", &hash)));

        // No Tokio runtime at all: hashed inline rather than panicking.
        let hash = futures::executor::block_on(hash_password_async("plain")).unwrap();
        assert!(futures::executor::block_on(verify_password_async(
            "plain", &hash
        )));
    }

    /// The point of the async pair: while Argon2 runs, the worker thread keeps
    /// serving its other connections.
    #[actix_web::test]
    async fn hashing_does_not_block_the_worker_thread() {
        let started = std::time::Instant::now();
        let slow = off_the_worker(|| std::thread::sleep(Duration::from_millis(400)));
        let other_connection = async {
            actix_web::rt::time::sleep(Duration::from_millis(10)).await;
            started.elapsed()
        };
        let (slow, served_after) = futures::join!(slow, other_connection);
        slow.unwrap();
        assert!(
            served_after < Duration::from_millis(300),
            "the worker was blocked for {served_after:?}"
        );
    }

    #[test]
    fn concurrent_hashes_are_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let jobs = (0..MAX_CONCURRENT_HASHES * 3).map(|_| {
                off_the_worker(|| {
                    let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
                    PEAK.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    RUNNING.fetch_sub(1, Ordering::SeqCst);
                })
            });
            for result in futures::future::join_all(jobs).await {
                result.unwrap();
            }
        });
        let peak = PEAK.load(Ordering::SeqCst);
        assert!(
            (1..=MAX_CONCURRENT_HASHES).contains(&peak),
            "{peak} hashes ran at once"
        );
    }

    #[test]
    fn tokens_are_stored_as_their_sha256() {
        // FIPS 180-2's "abc" vector: the stored form is plain SHA-256, so any
        // tool can recompute it.
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let (raw, hash) = new_single_use_token();
        assert_eq!(hash, hash_token(&raw));
        assert_ne!(raw, hash);
        // 256 bits, URL-safe as it is: no escaping needed in a link.
        assert_eq!(raw.len(), 43);
        assert!(
            raw.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "{raw}"
        );
        assert_ne!(new_single_use_token().0, raw);
    }

    #[actix_web::test]
    async fn issue_reset_token_stores_only_the_hash_with_an_expiry() {
        let pool = memory_pool().await;
        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, reset_token TEXT, \
             reset_token_expires_at DATETIME)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (id) VALUES (1)")
            .execute(&pool)
            .await
            .unwrap();

        let raw = issue_reset_token(&pool, 1).await.unwrap();
        let (stored, expires): (String, chrono::NaiveDateTime) =
            sqlx::query_as("SELECT reset_token, reset_token_expires_at FROM users WHERE id = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, hash_token(&raw));
        assert_ne!(stored, raw);
        let ttl = expires - chrono::Utc::now().naive_utc();
        assert!(ttl > chrono::Duration::hours(TOKEN_TTL_HOURS - 1), "{ttl}");
        assert!(ttl <= chrono::Duration::hours(TOKEN_TTL_HOURS), "{ttl}");

        assert!(matches!(
            issue_reset_token(&pool, 2).await,
            Err(crate::error::AppError::NotFound(_))
        ));
    }

    #[test]
    fn require_admin_and_permission_gate_by_role() {
        let admin = AuthUser::<DefaultRole> {
            claims: Claims {
                sub: 1,
                role: DefaultRole::Admin,
                exp: 0,
                iat: 0,
            },
            grants: None,
        };
        let user = AuthUser::<DefaultRole> {
            claims: Claims {
                sub: 2,
                role: DefaultRole::User,
                exp: 0,
                iat: 0,
            },
            grants: None,
        };

        assert!(admin.require_admin().is_ok());
        assert!(admin.require_permission("anything").is_ok());
        assert!(user.require_admin().is_err());
        assert!(user.require_permission("users.read").is_err());
    }
}
