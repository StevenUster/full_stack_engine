//! Per-client-IP rate limiting, as Actix middleware over [`governor`].
//!
//! # Why this is hand-written
//!
//! This used to wrap `actix-governor`. That crate is **GPL-3.0-or-later**, while
//! this framework publishes as `MIT OR Apache-2.0` — so linking it made every
//! binary built on the framework a GPLv3 derivative work, contradicting the
//! declared licence. The algorithm lives in [`governor`] itself, which is MIT;
//! only the Actix glue was GPL, and the framework already supplied its own key
//! extraction, which was most of that glue.
//!
//! So this module is the glue, written against `governor`'s public API:
//! extract a key, ask the limiter, and either call the inner service or answer
//! `429`.
//!
//! # Shared buckets
//!
//! Actix builds the middleware stack **once per worker thread**. A limiter
//! created per worker would multiply the effective limit by the worker count, so
//! every limiter here is an `Arc` handed out from a process-wide cache keyed by
//! call site (see `shared_limiter`). One IP therefore gets one bucket for the
//! whole process.
//!
//! # Who is the client
//!
//! The bucket is the TCP peer's address unless that peer is one of the
//! operator's own reverse proxies, listed in `TRUSTED_PROXIES` (see
//! [`TrustedProxies`]). Only then are `X-Forwarded-For` / `X-Real-IP` read.
//! The headers used to be honoured from anyone, so a client that reached
//! the app port directly chose its own bucket on every request — and with it
//! an unlimited number of login attempts. Trusting nobody by default means an
//! app behind a proxy that forgets the setting puts every visitor in the
//! proxy's one bucket: an outage that is noticed at once, rather than a hole
//! that is not.

use std::collections::HashMap;
use std::future::{Ready, ready};
use std::hash::Hash;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use actix_web::body::EitherBody;
use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::http::header::{HeaderMap, RETRY_AFTER};
use actix_web::{HttpRequest, HttpResponse, HttpResponseBuilder};
use governor::clock::{Clock, DefaultClock};
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{NotUntil, Quota, RateLimiter};
use ipnet::IpNet;

/// A keyed limiter. `DefaultKeyedStateStore` is a sharded `DashMap`, so requests
/// from different addresses don't contend on one lock.
type Limiter<K> = RateLimiter<K, DefaultKeyedStateStore<K>, DefaultClock>;

/// How often the limiter prunes keys whose buckets have fully refilled.
///
/// Without this the keyed store grows by one entry per distinct address, for the
/// life of the process — so a scanner rotating through addresses would be a slow
/// memory leak. `governor::retain_recent` only drops keys indistinguishable from
/// a fresh bucket, so pruning can never hand anyone extra allowance.
const PRUNE_INTERVAL: Duration = Duration::from_mins(1);

/// The operator's own reverse proxies: the only peers whose `X-Forwarded-For`
/// and `X-Real-IP` headers are believed. `TRUSTED_PROXIES` in the environment,
/// validated at boot (see [`crate::config`]).
///
/// Empty — the default — trusts nobody: every request is keyed on its TCP peer
/// address, and forwarding headers are ignored, because from anyone but a
/// proxy the operator runs they are whatever the client chose to send.
///
/// An app behind a reverse proxy **must** list it — the proxy's address, or
/// the private ranges of the container network when the app port is not
/// published (`10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7`). Otherwise
/// every visitor arrives from the proxy's address and shares its one
/// rate-limit bucket.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies(Arc<[IpNet]>);

impl TrustedProxies {
    /// Parses a comma-separated list of IP addresses and CIDR ranges, IPv4 or
    /// IPv6: `10.0.0.0/8, 192.168.1.10, fd00::/8`. Blank entries are skipped,
    /// so an empty string is the empty list.
    ///
    /// # Errors
    ///
    /// Every entry that is neither an address nor a range, so a boot reports
    /// all of them at once.
    pub fn parse(list: &str) -> Result<Self, Vec<String>> {
        let mut nets = Vec::new();
        let mut bad = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let parsed = if entry.contains('/') {
                // `trunc` so `10.0.0.1/8` means what its author meant — and
                // prints as the range it covers.
                entry.parse::<IpNet>().ok().map(|net| net.trunc())
            } else {
                entry
                    .parse::<IpAddr>()
                    .ok()
                    .map(|ip| IpNet::from(ip.to_canonical()))
            };
            match parsed {
                Some(net) => nets.push(net),
                None => bad.push(entry.to_string()),
            }
        }
        if bad.is_empty() {
            Ok(Self(nets.into()))
        } else {
            Err(bad)
        }
    }

    /// Whether `ip` is one of the trusted proxies. An IPv4-mapped IPv6 peer
    /// (`::ffff:10.0.0.2`, what a dual-stack socket reports) matches the IPv4
    /// range it maps to.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.iter().any(|net| net.contains(&ip))
    }

    /// `true` when no proxy is trusted (the default).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The client address of a request, as rate limiting and the request span
/// (`client.address`) see it — one answer to "who made this call" across the
/// framework.
///
/// The TCP peer address, unless the peer is a [`TrustedProxies`] entry (read
/// from the app data, where the framework puts the boot configuration's). For
/// a trusted peer, `X-Forwarded-For` is walked from the right — each proxy
/// appends the address it accepted the connection from — and the first entry
/// that is not itself a trusted proxy is the client; entries further left were
/// written by that client and are never reached. Without a usable entry,
/// `X-Real-IP`, then the peer.
///
/// IPv6 clients are bucketed per `/56` prefix rather than per address, since a
/// single customer is often handed a whole prefix.
pub(crate) fn client_ip(req: &ServiceRequest) -> Result<IpAddr, KeyError> {
    client_ip_of(req.request())
}

/// [`client_ip`] for a handler, which has an [`HttpRequest`].
pub(crate) fn client_ip_of(req: &HttpRequest) -> Result<IpAddr, KeyError> {
    client_addr_of(req)
        .map(bucket)
        .ok_or(KeyError("could not determine the client address"))
}

/// The client's own address — [`client_ip_of`] without the IPv6 `/56`
/// bucketing, for the audit log.
pub(crate) fn client_addr_of(req: &HttpRequest) -> Option<IpAddr> {
    let peer = req.peer_addr().map(|socket| socket.ip().to_canonical())?;
    Some(match req.app_data::<TrustedProxies>() {
        Some(trusted) if trusted.contains(peer) => {
            forwarded_client(req.headers(), trusted).unwrap_or(peer)
        }
        _ => peer,
    })
}

/// The client a trusted proxy reported, or `None` when it reported nothing
/// usable. See [`client_ip`].
fn forwarded_client(headers: &HeaderMap, trusted: &TrustedProxies) -> Option<IpAddr> {
    // Every `X-Forwarded-For` line, in order: a proxy may add its own line
    // rather than extend the last one, and the list reads across them.
    let lines: Vec<_> = headers.get_all("x-forwarded-for").collect();
    'walk: for line in lines.into_iter().rev() {
        // A line that is not text was not written by a proxy; stop rather
        // than step past it into what the client wrote.
        let Ok(line) = line.to_str() else { break };
        for hop in line.rsplit(',') {
            match parse_hop(hop) {
                Some(ip) if trusted.contains(ip) => {}
                Some(ip) => return Some(ip),
                // Garbage where an address belongs: same reasoning.
                None => break 'walk,
            }
        }
    }

    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_hop)
}

/// One forwarded address: `203.0.113.7`, `2001:db8::1`, `[2001:db8::1]`, or
/// either with a port (some proxies append `ip:port`).
fn parse_hop(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim();
    let ip = hop
        .parse::<IpAddr>()
        .ok()
        .or_else(|| hop.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| {
            hop.strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .and_then(|h| h.parse::<IpAddr>().ok())
        })?;
    Some(ip.to_canonical())
}

/// The bucket an address falls in: itself for IPv4, its `/56` for IPv6.
fn bucket(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ipv6) => {
            let mut octets = ipv6.octets();
            octets[7..16].fill(0);
            IpAddr::V6(octets.into())
        }
        IpAddr::V4(_) => ip,
    }
}

/// A request that cannot be keyed, and so cannot be rate limited.
///
/// The request is **rejected**, not waved through: in practice this only happens
/// when there is no peer address at all (a non-TCP transport), and failing open
/// would turn a misconfiguration into an unmetered endpoint.
#[derive(Debug, Clone, Copy)]
pub struct KeyError(pub &'static str);

/// How a request is keyed for rate-limiting purposes.
///
/// Implement this to limit on something other than the client address — an API
/// token, a tenant id. Whatever the key, it must not be derived from a value the
/// client can choose freely, or a caller can mint themselves a fresh bucket per
/// request.
pub trait RequestKey: Clone + 'static {
    /// One bucket per distinct value.
    type Key: Clone + Eq + Hash + Send + Sync + 'static;

    /// The key for this request.
    ///
    /// `Ok(None)` exempts the request from limiting entirely — return it only
    /// for something the server decides (a path prefix, say), never for
    /// anything the client controls.
    ///
    /// # Errors
    ///
    /// Return [`KeyError`] when no key can be determined; the request is
    /// rejected with `500`.
    fn key(&self, req: &ServiceRequest) -> Result<Option<Self::Key>, KeyError>;
}

/// Keys per client IP: the TCP peer, or — when the peer is one of the
/// [`TrustedProxies`] — the client that proxy reported. Forwarding headers from
/// any other peer are ignored, so a client reaching the app directly cannot
/// pick its own bucket.
#[derive(Clone, Copy)]
pub struct ProxyIp;

impl RequestKey for ProxyIp {
    type Key = IpAddr;

    fn key(&self, req: &ServiceRequest) -> Result<Option<Self::Key>, KeyError> {
        client_ip(req).map(Some)
    }
}

/// True when `path` equals `prefix` or is a child path of it (`/api` matches
/// `/api` and `/api/events`, but not `/apidocs`).
fn path_has_prefix(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    prefix.is_empty()
        || path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Keys per client IP, but exempts configured path prefixes — e.g. a public
/// `/api` consumed server-side by an SSR site, which would otherwise be
/// throttled as one very busy client.
///
/// Exemption is decided **only** by the request path against a list fixed at
/// boot, never from anything the client sends, so it cannot be spoofed to escape
/// limiting on other routes.
#[derive(Clone)]
pub struct ProxyIpExceptPaths {
    exempt_prefixes: Arc<[String]>,
}

impl RequestKey for ProxyIpExceptPaths {
    type Key = IpAddr;

    fn key(&self, req: &ServiceRequest) -> Result<Option<Self::Key>, KeyError> {
        let path = req.path();
        if self
            .exempt_prefixes
            .iter()
            .any(|prefix| path_has_prefix(path, prefix))
        {
            return Ok(None);
        }
        client_ip(req).map(Some)
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// The middleware
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// A limiter plus the pruning bookkeeping that keeps its key store bounded.
struct Shared<Key: Clone + Eq + Hash> {
    limiter: Limiter<Key>,
    /// Seconds since `start` at which the store was last pruned.
    last_prune: AtomicU64,
    start: std::time::Instant,
}

impl<Key: Clone + Eq + Hash> Shared<Key> {
    fn new(quota: Quota) -> Self {
        Self {
            limiter: RateLimiter::keyed(quota),
            last_prune: AtomicU64::new(0),
            start: std::time::Instant::now(),
        }
    }

    /// Prunes fully-refilled buckets at most once per [`PRUNE_INTERVAL`].
    ///
    /// Called on the request path rather than from a background task: the check
    /// is one atomic load, and a limiter with no traffic needs no pruning.
    fn maybe_prune(&self) {
        let elapsed = self.start.elapsed().as_secs();
        let last = self.last_prune.load(Ordering::Relaxed);
        if elapsed.saturating_sub(last) < PRUNE_INTERVAL.as_secs() {
            return;
        }
        // Whoever wins the swap does the work; everyone else moves on.
        if self
            .last_prune
            .compare_exchange(last, elapsed, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.limiter.retain_recent();
        }
    }
}

/// Rate-limiting middleware. Build one with [`auth_rate_limiter`],
/// [`general_rate_limiter`], [`custom_rate_limiter`] or
/// [`global_rate_limiter`], then `.wrap()` it.
pub struct RateLimit<K: RequestKey> {
    shared: Arc<Shared<K::Key>>,
    key: K,
}

impl<K: RequestKey> Clone for RateLimit<K> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            key: self.key.clone(),
        }
    }
}

impl<S, B, K> Transform<S, ServiceRequest> for RateLimit<K>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
    B: 'static,
    K: RequestKey,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = actix_web::Error;
    type Transform = RateLimitService<S, K>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(RateLimitService {
            service,
            shared: Arc::clone(&self.shared),
            key: self.key.clone(),
        }))
    }
}

/// The instantiated middleware. Not named by callers.
pub struct RateLimitService<S, K: RequestKey> {
    service: S,
    shared: Arc<Shared<K::Key>>,
    key: K,
}

impl<S, B, K> Service<ServiceRequest> for RateLimitService<S, K>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = actix_web::Error> + 'static,
    B: 'static,
    K: RequestKey,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let outcome = match self.key.key(&req) {
            Err(KeyError(reason)) => Err(refuse(
                HttpResponse::InternalServerError(),
                format!("rate limiting: {reason}"),
            )),
            // Exempt: straight through, no bucket touched.
            Ok(None) => Ok(()),
            Ok(Some(key)) => {
                self.shared.maybe_prune();
                self.shared
                    .limiter
                    .check_key(&key)
                    .map_err(|not_until| too_many_requests(&not_until))
            }
        };

        match outcome {
            Ok(()) => {
                let fut = self.service.call(req);
                Box::pin(async move { Ok(fut.await?.map_into_left_body()) })
            }
            Err(response) => Box::pin(ready(Ok(req.into_response(response.map_into_right_body())))),
        }
    }
}

/// A refusal body. Plain text, because a rejected request must not cost a
/// template render — that is the work being shed.
fn refuse(mut builder: HttpResponseBuilder, message: String) -> HttpResponse {
    builder
        .content_type("text/plain; charset=utf-8")
        .body(message)
}

/// The `429` for an exhausted bucket, saying when to come back.
fn too_many_requests(not_until: &NotUntil<<DefaultClock as Clock>::Instant>) -> HttpResponse {
    // Round up: a `Retry-After: 0` invites an immediate retry that is certain
    // to be refused again.
    let wait = not_until
        .wait_time_from(DefaultClock::default().now())
        .as_secs()
        .saturating_add(1);
    let mut response = HttpResponse::TooManyRequests();
    response.insert_header((RETRY_AFTER, wait.to_string()));
    refuse(response, "Too many requests".to_string())
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Per-account limits, checked in a handler
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// The longest account name kept as a key. An email address is at most 254
/// characters; anything longer is cut, so a client cannot make one bucket
/// cost kilobytes.
const MAX_ACCOUNT_KEY_BYTES: usize = 320;

/// One bucket per (client address, account name) — e.g. per IP and email
/// address on the login form, so guessing one account's password from one
/// address stays slow even where the per-IP limit has to be generous enough
/// for a whole NAT (an event's Wi-Fi) to sign in at once.
///
/// Checked inside the handler rather than as middleware, because the account
/// is in the form body, which middleware cannot read without buffering every
/// request. Keyed per address as well as per account so a stranger cannot
/// lock a user out by spending that user's attempts from elsewhere.
///
/// Process-wide (a `static`), like every limiter here.
pub(crate) struct AccountLimit(Shared<(IpAddr, String)>);

impl AccountLimit {
    /// `burst` attempts at once, then one more every `seconds_per_request`.
    ///
    /// # Panics
    ///
    /// Panics if either argument is zero (see [`quota_every`]).
    pub(crate) fn every(seconds_per_request: u64, burst: u32) -> Self {
        Self(Shared::new(quota_every(seconds_per_request, burst)))
    }

    /// Takes one attempt at `account` for this client: `None` when it may go
    /// ahead, otherwise the response to send instead — a `429` with
    /// `Retry-After`, or a `500` when the request has no client address at all
    /// (rejected, never waved through; see [`KeyError`]).
    ///
    /// `account` should already be normalized (`text::normalize_email`), or
    /// `Anna@…` and `anna@…` are two buckets.
    pub(crate) fn refusal(&self, req: &HttpRequest, account: &str) -> Option<HttpResponse> {
        let ip = match client_ip_of(req) {
            Ok(ip) => ip,
            Err(KeyError(reason)) => {
                return Some(refuse(
                    HttpResponse::InternalServerError(),
                    format!("rate limiting: {reason}"),
                ));
            }
        };
        let mut end = account.len().min(MAX_ACCOUNT_KEY_BYTES);
        while !account.is_char_boundary(end) {
            end -= 1;
        }
        self.0.maybe_prune();
        self.0
            .limiter
            .check_key(&(ip, account[..end].to_string()))
            .err()
            .map(|not_until| too_many_requests(&not_until))
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Constructors
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// `burst` requests immediately, then one more every `seconds_per_request`.
///
/// # Panics
///
/// Panics if either argument is zero — a limiter that allows nothing, or refills
/// infinitely fast, is a programming error rather than a configuration to honour.
fn quota_every(seconds_per_request: u64, burst: u32) -> Quota {
    let burst = NonZeroU32::new(burst).expect("rate limiter burst size must be non-zero");
    let period = Duration::from_secs(seconds_per_request);
    Quota::with_period(period)
        .expect("rate limiter period must be non-zero")
        .allow_burst(burst)
}

/// `per_second` requests per second sustained, with `burst` available at once.
///
/// # Panics
///
/// Panics if either argument is zero.
fn quota_per_second(per_second: u64, burst: u32) -> Quota {
    let burst = NonZeroU32::new(burst).expect("rate limiter burst size must be non-zero");
    // Expressed as a refill interval so a non-integer rate stays exact.
    let period = Duration::from_secs(1)
        .checked_div(u32::try_from(per_second).unwrap_or(u32::MAX))
        .expect("rate limiter rate must be non-zero");
    Quota::with_period(period)
        .expect("rate limiter period must be non-zero")
        .allow_burst(burst)
}

/// The process-wide limiter for a call site, created on first use.
///
/// Apps call `auth_rate_limiter()` & co. inside `configure(...)`, which actix
/// runs once **per worker thread**. Without this cache each worker would get its
/// own buckets and the effective per-IP limit would be multiplied by the worker
/// count. Keyed by call site *and* rate, so distinct endpoints keep separate
/// buckets while every worker shares one per endpoint.
fn shared_limiter<Key: Clone + Eq + Hash + Send + Sync + 'static>(
    caller: &'static std::panic::Location<'static>,
    quota: Quota,
) -> Arc<Shared<Key>> {
    type Cache = Mutex<HashMap<CacheKey, Arc<dyn std::any::Any + Send + Sync>>>;
    // Call site plus rate, so two endpoints never share allowance even when
    // they ask for the same numbers.
    type CacheKey = (&'static str, u32, u32, u128, u32);
    static LIMITERS: OnceLock<Cache> = OnceLock::new();

    let cache_key = (
        caller.file(),
        caller.line(),
        caller.column(),
        quota.replenish_interval().as_nanos(),
        quota.burst_size().get(),
    );

    let mut cache = LIMITERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("rate limiter cache mutex poisoned");

    let entry = cache
        .entry(cache_key)
        .or_insert_with(|| {
            Arc::new(Shared::<Key>::new(quota)) as Arc<dyn std::any::Any + Send + Sync>
        })
        .clone();
    drop(cache);

    // The downcast cannot fail: the cache key includes the call site, and one
    // call site always constructs the same key type.
    entry
        .downcast::<Shared<Key>>()
        .expect("one call site always uses one key type")
}

/// Site-wide, per-client-IP rate limiter applied to **every** request, as a
/// first line of defence against L7 floods and abusive scrapers from a single
/// source.
///
/// Built once at boot and cloned into each worker, so the limit is per IP for
/// the whole process rather than per worker thread.
///
/// `exempt_prefixes` are path prefixes that skip the limiter entirely (e.g.
/// `["/api"]` for a public API an SSR site hammers from one address). Exemption
/// is path-based and cannot be spoofed. Keep the list tight — an exempt path has
/// no per-IP cap at all.
///
/// Generous by default so normal browsing (a page load bursts many asset
/// requests) is never affected; tune with `GLOBAL_RATE_LIMIT_PER_SECOND` and
/// `GLOBAL_RATE_LIMIT_BURST` (see [`crate::config`]).
///
/// Note: this is a coarse app-level guard. Volumetric or distributed floods
/// still have to be absorbed upstream (CDN, network layer); per-IP limiting only
/// caps what any one address can do.
///
/// # Panics
///
/// Panics if the configured rate or burst is zero, which [`crate::config`]
/// rejects before this is reached.
#[must_use]
pub fn global_rate_limiter(
    exempt_prefixes: &[String],
    limits: crate::config::RateLimitConfig,
) -> RateLimit<ProxyIpExceptPaths> {
    RateLimit {
        shared: Arc::new(Shared::new(quota_per_second(
            limits.per_second,
            limits.burst,
        ))),
        key: ProxyIpExceptPaths {
            exempt_prefixes: Arc::from(exempt_prefixes.to_vec()),
        },
    }
}

/// Rate limiter for authentication-like endpoints: one request per 10 seconds
/// per client address. Enforced process-wide.
///
/// Strict, and therefore shared badly: everyone behind one NAT (an event's
/// Wi-Fi, an office) is one client address and gets one request per 10
/// seconds between them. The built-in auth module no longer uses it for that
/// reason — it pairs a NAT-tolerant per-address limit with a per-account one
/// (see `auth_module`).
///
/// # Panics
///
/// Never in practice — the rate is a non-zero constant.
#[must_use]
#[track_caller]
pub fn auth_rate_limiter() -> RateLimit<ProxyIp> {
    RateLimit {
        shared: shared_limiter(std::panic::Location::caller(), quota_every(10, 1)),
        key: ProxyIp,
    }
}

/// Rate limiter for general endpoints: a burst of 100, refilling one per second.
/// Enforced process-wide.
///
/// # Panics
///
/// Never in practice — the rate is a non-zero constant.
#[must_use]
#[track_caller]
pub fn general_rate_limiter() -> RateLimit<ProxyIp> {
    RateLimit {
        shared: shared_limiter(std::panic::Location::caller(), quota_every(1, 100)),
        key: ProxyIp,
    }
}

/// Rate limiter with an app-chosen rate, for endpoints that need something other
/// than the auth/general presets — e.g. `custom_rate_limiter(3600, 1)` for one
/// password-reset email per hour per client. Enforced process-wide.
///
/// # Panics
///
/// Panics if `seconds_per_request` or `burst_size` is zero.
#[must_use]
#[track_caller]
pub fn custom_rate_limiter(seconds_per_request: u64, burst_size: u32) -> RateLimit<ProxyIp> {
    RateLimit {
        shared: shared_limiter(
            std::panic::Location::caller(),
            quota_every(seconds_per_request, burst_size),
        ),
        key: ProxyIp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::StatusCode;
    use actix_web::test::TestRequest;
    // Aliased: a bare `test` import shadows the built-in `#[test]` attribute.
    use actix_web::{App, HttpResponse, test as actix_test, web};

    #[test]
    fn path_has_prefix_matches_exact_and_children_only() {
        assert!(path_has_prefix("/api", "/api"));
        assert!(path_has_prefix("/api/events", "/api"));
        assert!(path_has_prefix("/api/events", "/api/"));
        // Sibling paths that merely share the prefix string are not matched.
        assert!(!path_has_prefix("/apidocs", "/api"));
        assert!(!path_has_prefix("/foo", "/api"));
    }

    fn proxies(list: &str) -> TrustedProxies {
        TrustedProxies::parse(list).unwrap()
    }

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    /// What `client_ip` resolves for a request from `peer` (a socket address)
    /// carrying `headers`, with `trusted` in the app data — where the
    /// framework puts the boot configuration's `TRUSTED_PROXIES`. Headers are
    /// appended, so a name given twice is two header lines.
    fn resolve(peer: &str, trusted: Option<&TrustedProxies>, headers: &[(&str, &str)]) -> IpAddr {
        let mut req = TestRequest::default().peer_addr(peer.parse().unwrap());
        if let Some(trusted) = trusted {
            req = req.app_data(trusted.clone());
        }
        for (name, value) in headers {
            req = req.append_header((*name, *value));
        }
        client_ip(&req.to_srv_request()).unwrap()
    }

    #[test]
    fn without_trusted_proxies_the_peer_is_the_client() {
        // The default. A client reaching the app directly used to pick its
        // own bucket on every request by sending a new `X-Forwarded-For`.
        let spoofed = [("X-Forwarded-For", "6.6.6.6"), ("X-Real-IP", "7.7.7.7")];
        assert_eq!(resolve("198.51.100.20:4000", None, &spoofed), ip("198.51.100.20"));
        assert_eq!(
            resolve("198.51.100.20:4000", Some(&TrustedProxies::default()), &spoofed),
            ip("198.51.100.20")
        );
    }

    #[test]
    fn forwarding_headers_from_an_untrusted_peer_are_ignored() {
        // A proxy is configured, but this request did not come through it.
        let trusted = proxies("10.0.0.0/8");
        let spoofed = [("X-Forwarded-For", "6.6.6.6"), ("X-Real-IP", "7.7.7.7")];
        assert_eq!(
            resolve("203.0.113.50:4000", Some(&trusted), &spoofed),
            ip("203.0.113.50")
        );
    }

    #[test]
    fn a_trusted_proxy_reports_the_client_it_saw() {
        // The client prepended `6.6.6.6`; the proxy appended what it saw.
        let trusted = proxies("10.0.0.1");
        assert_eq!(
            resolve(
                "10.0.0.1:4000",
                Some(&trusted),
                &[("X-Forwarded-For", "6.6.6.6, 203.0.113.7")]
            ),
            ip("203.0.113.7")
        );
    }

    #[test]
    fn a_chain_of_trusted_proxies_is_walked_from_the_right() {
        // CDN edge (192.0.2.10) -> load balancer (10.0.0.5) -> ingress
        // (10.0.0.2, the peer). The client is the first untrusted hop from the
        // right; `6.6.6.6` is what it claimed and is never reached.
        let trusted = proxies("10.0.0.0/8, 192.0.2.10");
        assert_eq!(
            resolve(
                "10.0.0.2:4000",
                Some(&trusted),
                &[(
                    "X-Forwarded-For",
                    "6.6.6.6, 203.0.113.9, 192.0.2.10, 10.0.0.5"
                )]
            ),
            ip("203.0.113.9")
        );
        // The same chain spread over several header lines reads the same.
        assert_eq!(
            resolve(
                "10.0.0.2:4000",
                Some(&trusted),
                &[
                    ("X-Forwarded-For", "6.6.6.6, 203.0.113.9"),
                    ("X-Forwarded-For", "192.0.2.10, 10.0.0.5"),
                ]
            ),
            ip("203.0.113.9")
        );
    }

    #[test]
    fn a_trusted_peer_falls_back_to_real_ip_then_to_itself() {
        let trusted = proxies("10.0.0.0/8");
        let peer = "10.0.0.1:4000";
        assert_eq!(
            resolve(peer, Some(&trusted), &[("X-Real-IP", "198.51.100.4")]),
            ip("198.51.100.4")
        );
        // Every forwarded hop is a trusted proxy: nothing to report from it.
        assert_eq!(
            resolve(
                peer,
                Some(&trusted),
                &[("X-Forwarded-For", "10.0.0.7"), ("X-Real-IP", "198.51.100.4")]
            ),
            ip("198.51.100.4")
        );
        assert_eq!(resolve(peer, Some(&trusted), &[]), ip("10.0.0.1"));
    }

    #[test]
    fn garbage_in_the_chain_stops_the_walk() {
        // Stepping past an entry no proxy would write could only lead into
        // what the client wrote.
        let trusted = proxies("10.0.0.0/8");
        assert_eq!(
            resolve(
                "10.0.0.1:4000",
                Some(&trusted),
                &[("X-Forwarded-For", "6.6.6.6, unknown, 10.0.0.3")]
            ),
            ip("10.0.0.1")
        );
    }

    #[test]
    fn forwarded_entries_may_carry_ports_and_brackets() {
        let trusted = proxies("10.0.0.1");
        let via_proxy = |xff: &str| {
            resolve(
                "10.0.0.1:4000",
                Some(&trusted),
                &[("X-Forwarded-For", xff)],
            )
        };
        assert_eq!(via_proxy("203.0.113.7:4711"), ip("203.0.113.7"));
        assert_eq!(via_proxy("[2001:db8::1]:443"), ip("2001:db8::"));
        assert_eq!(via_proxy("[2001:db8::1]"), ip("2001:db8::"));
    }

    #[test]
    fn ipv4_mapped_peers_match_ipv4_ranges() {
        // What a dual-stack socket reports for an IPv4 connection.
        let trusted = proxies("10.0.0.0/8");
        assert_eq!(
            resolve(
                "[::ffff:10.0.0.1]:4000",
                Some(&trusted),
                &[("X-Forwarded-For", "203.0.113.7")]
            ),
            ip("203.0.113.7")
        );
        // And an untrusted one is keyed as the IPv4 address it is.
        assert_eq!(
            resolve("[::ffff:198.51.100.1]:4000", Some(&trusted), &[]),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn client_ip_buckets_ipv6_per_56_prefix() {
        let direct = |addr: &str| resolve(&format!("[{addr}]:4000"), None, &[]);
        // Same /56: one customer prefix maps to one bucket.
        assert_eq!(
            direct("2001:db8:1:100::1"),
            direct("2001:db8:1:1ff:aaaa:bbbb:cccc:dddd")
        );
        // Different /56 prefixes stay separate buckets.
        assert_ne!(direct("2001:db8:1:100::1"), direct("2001:db8:2:100::1"));

        // The same holds for a client reported by a trusted proxy.
        let trusted = proxies("fd00::/8");
        let forwarded = |addr: &str| {
            resolve(
                "[fd00::1]:4000",
                Some(&trusted),
                &[("X-Forwarded-For", addr)],
            )
        };
        assert_eq!(
            forwarded("2001:db8:1:100::1"),
            forwarded("2001:db8:1:1ff::2")
        );
    }

    #[test]
    fn a_request_without_a_peer_cannot_be_keyed() {
        // Not even from headers: with no peer there is no telling whether
        // they came from a trusted proxy.
        let req = TestRequest::default()
            .app_data(proxies("10.0.0.0/8"))
            .insert_header(("X-Forwarded-For", "203.0.113.7"))
            .to_srv_request();
        assert!(client_ip(&req).is_err());
    }

    /// The trust list reaches app-level middleware from `App::app_data`,
    /// where the framework registers it — the global rate limiter is the
    /// outermost layer, so it must see it too.
    #[actix_web::test]
    async fn the_rate_limiter_keys_on_the_resolved_client() {
        let app = actix_test::init_service(
            App::new()
                .app_data(proxies("10.0.0.1"))
                .wrap(custom_rate_limiter(3600, 1))
                .route(
                    "/",
                    web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                ),
        )
        .await;
        let call = |peer: &str, xff: &str| {
            actix_test::call_service(
                &app,
                TestRequest::get()
                    .uri("/")
                    .peer_addr(peer.parse().unwrap())
                    .insert_header(("X-Forwarded-For", xff.to_string()))
                    .to_request(),
            )
        };

        // Through the proxy: one bucket per reported client.
        assert_eq!(call("10.0.0.1:1", "203.0.113.1").await.status(), StatusCode::OK);
        assert_eq!(call("10.0.0.1:1", "203.0.113.2").await.status(), StatusCode::OK);
        assert_eq!(
            call("10.0.0.1:1", "203.0.113.1").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // Directly: a fresh header buys no fresh bucket.
        assert_eq!(call("198.51.100.1:1", "203.0.113.3").await.status(), StatusCode::OK);
        assert_eq!(
            call("198.51.100.1:1", "203.0.113.4").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn account_limits_are_per_client_and_account() {
        let limit = AccountLimit::every(3600, 2);
        let from = |peer: &str| {
            TestRequest::default()
                .peer_addr(peer.parse().unwrap())
                .to_http_request()
        };
        let alice = from("203.0.113.40:1");
        assert!(limit.refusal(&alice, "anna@example.com").is_none());
        assert!(limit.refusal(&alice, "anna@example.com").is_none());
        let refused = limit
            .refusal(&alice, "anna@example.com")
            .expect("the third attempt is refused");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(refused.headers().contains_key(RETRY_AFTER));

        // Another account from the same address, and the same account from
        // another address, are their own buckets — so nobody can lock Anna
        // out from elsewhere.
        assert!(limit.refusal(&alice, "ben@example.com").is_none());
        assert!(
            limit
                .refusal(&from("203.0.113.41:1"), "anna@example.com")
                .is_none()
        );
    }

    #[test]
    fn account_keys_are_capped_without_splitting_a_character() {
        let limit = AccountLimit::every(3600, 1);
        let req = TestRequest::default()
            .peer_addr("203.0.113.42:1".parse().unwrap())
            .to_http_request();
        // Multi-byte characters straddling the cap must not panic, and two
        // names identical up to the cap are one bucket.
        let long = "é".repeat(400);
        assert!(limit.refusal(&req, &format!("{long}a")).is_none());
        assert!(limit.refusal(&req, &format!("{long}b")).is_some());
    }

    #[test]
    fn exempt_prefixes_are_matched_by_path_only() {
        let key = ProxyIpExceptPaths {
            exempt_prefixes: Arc::from(vec!["/api".to_string()]),
        };

        let exempt = TestRequest::with_uri("/api/events")
            .peer_addr("192.0.2.9:4711".parse().unwrap())
            .to_srv_request();
        assert_eq!(key.key(&exempt).unwrap(), None, "/api should be exempt");

        // A path that merely shares the prefix string is still keyed per IP.
        let limited = TestRequest::with_uri("/apidocs")
            .peer_addr("192.0.2.9:4711".parse().unwrap())
            .to_srv_request();
        assert!(key.key(&limited).unwrap().is_some());
    }

    /// The behaviour that actually matters: the n+1'th request in the window is
    /// refused, with a `Retry-After` a client can act on.
    #[actix_web::test]
    async fn requests_beyond_the_burst_are_refused_with_retry_after() {
        let app = actix_test::init_service(
            App::new()
                // One request per hour, burst of 2 — the shape of the
                // password-reset limiter.
                .wrap(custom_rate_limiter(3600, 2))
                .route(
                    "/",
                    web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                ),
        )
        .await;

        let call = || {
            actix_test::call_service(
                &app,
                TestRequest::get()
                    .uri("/")
                    .peer_addr("203.0.113.10:1111".parse().unwrap())
                    .to_request(),
            )
        };

        assert_eq!(call().await.status(), StatusCode::OK);
        assert_eq!(call().await.status(), StatusCode::OK);

        let refused = call().await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = refused
            .headers()
            .get(RETRY_AFTER)
            .expect("a 429 must say when to come back")
            .to_str()
            .unwrap()
            .parse::<u64>()
            .expect("Retry-After should be a whole number of seconds");
        // Rounded up, so a client obeying it does not retry into another refusal.
        assert!(retry_after >= 1, "Retry-After was {retry_after}");
    }

    /// Buckets are per key: one client exhausting its allowance must not affect
    /// anyone else.
    #[actix_web::test]
    async fn one_clients_limit_does_not_affect_another() {
        let app = actix_test::init_service(App::new().wrap(custom_rate_limiter(3600, 1)).route(
            "/",
            web::get().to(|| async { HttpResponse::Ok().body("ok") }),
        ))
        .await;

        let call = |ip: &str| {
            actix_test::call_service(
                &app,
                TestRequest::get()
                    .uri("/")
                    .peer_addr(format!("{ip}:1111").parse().unwrap())
                    .to_request(),
            )
        };

        assert_eq!(call("203.0.113.20").await.status(), StatusCode::OK);
        assert_eq!(
            call("203.0.113.20").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // A different address still has its full allowance.
        assert_eq!(call("203.0.113.21").await.status(), StatusCode::OK);
    }

    /// An exempt path has no bucket at all, however often it is called.
    #[actix_web::test]
    async fn exempt_paths_are_never_limited() {
        let app = actix_test::init_service(
            App::new()
                .wrap(global_rate_limiter(
                    &["/api".to_string()],
                    crate::config::RateLimitConfig {
                        per_second: 1,
                        burst: 1,
                    },
                ))
                .route(
                    "/api/events",
                    web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                )
                .route(
                    "/page",
                    web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                ),
        )
        .await;

        let call = |path: &'static str| {
            actix_test::call_service(
                &app,
                TestRequest::get()
                    .uri(path)
                    .peer_addr("203.0.113.30:1111".parse().unwrap())
                    .to_request(),
            )
        };

        for _ in 0..5 {
            assert_eq!(call("/api/events").await.status(), StatusCode::OK);
        }
        // The same address is still limited on a non-exempt path.
        assert_eq!(call("/page").await.status(), StatusCode::OK);
        assert_eq!(call("/page").await.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    /// Each worker thread builds the middleware stack again; the buckets must
    /// still be shared, or the real limit is multiplied by the worker count.
    #[test]
    fn one_call_site_yields_one_shared_limiter() {
        // One call site executed repeatedly — exactly what actix does when it
        // builds the middleware stack once per worker thread.
        let per_worker = || custom_rate_limiter(60, 5);
        let a = per_worker();
        let b = per_worker();
        assert!(
            Arc::ptr_eq(&a.shared, &b.shared),
            "the same call site must reuse one limiter across workers, or the \
             effective limit is multiplied by the worker count"
        );
        // A clone shares it too.
        assert!(Arc::ptr_eq(&a.shared, &a.clone().shared));
    }

    /// Distinct call sites are distinct endpoints and must not share allowance.
    #[test]
    fn different_call_sites_get_separate_limiters() {
        let a = custom_rate_limiter(60, 5);
        let b = custom_rate_limiter(60, 5);
        assert!(!Arc::ptr_eq(&a.shared, &b.shared));
    }

    #[test]
    fn pruning_keeps_the_key_store_bounded() {
        // A 20ms refill so the test doesn't have to sleep for seconds. A bucket
        // becomes prunable once it is indistinguishable from fresh, which takes
        // a little over its full replenish time.
        let quota = Quota::with_period(Duration::from_millis(20))
            .unwrap()
            .allow_burst(NonZeroU32::new(1).unwrap());
        let shared = Shared::<IpAddr>::new(quota);

        for octet in 0..50u8 {
            let ip: IpAddr = format!("203.0.113.{octet}").parse().unwrap();
            let _ = shared.limiter.check_key(&ip);
        }
        assert_eq!(shared.limiter.len(), 50, "one bucket per address");

        // Without pruning the store grows by one entry per distinct address for
        // the life of the process. `retain_recent` drops only buckets
        // indistinguishable from fresh, so it can never grant extra allowance.
        std::thread::sleep(Duration::from_millis(200));
        shared.limiter.retain_recent();
        assert!(
            shared.limiter.len() < 50,
            "refilled buckets should be pruned, still {}",
            shared.limiter.len()
        );
    }
}
