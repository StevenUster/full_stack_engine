# Performance and hardening (framework 8)

What the framework does to every response, what it validates at boot, and the
two supply-chain checks that gate it. Written after measuring a real app, so the
numbers below are from `running-for-jesus-web` and the starter, not estimates.

## Responses

### Compression

`actix_web::middleware::Compress` is registered for every response, outside
`ErrorHandlers` so error pages are compressed too. Nothing was compressed
before: a 77 KB page went out as 77 KB even when the client asked for gzip.

### Asset caching

Theme assets under `_astro/` carry a content hash in the filename, so their
bytes can never change under the same URL. They are served
`Cache-Control: public, max-age=31536000, immutable`; everything else gets
`public, max-age=300, must-revalidate`.

Before this, a 44 KB stylesheet was re-downloaded in full on every navigation —
no `Cache-Control`, no `ETag`, nothing telling the browser it could keep the copy
it already had.

### Pages are not kept

A page is rendered from live data, so an HTML response to a GET is served
`Cache-Control: no-store` unless its handler set a policy of its own.

Without it, back/forward showed a page as it was. Forms post with a full page
load, so the history before a save belongs to an earlier document. Going back
there to the list showed the list from before the save:

- Chrome reloads such a history entry from its HTTP cache without asking the
  server. `no-cache` doesn't change that; only `no-store` does.
- A back/forward cache restores the old document itself.

`no-store` also keeps a page seen while signed in from coming back out of the
cache after sign-out. When a browser restores a page from its back/forward cache
anyway, the default theme's `Layout` fetches it again through the router and
keeps the scroll position.

The answer to a POST (a form shown again with its errors) keeps the browser's
default. A browser can show that page again only from its cache, so with
`no-store`, going back to it would show "Confirm Form Resubmission".

### The page payload

Every page's render context is serialised into `__fse-props__` for client-side
code. It used to include an `i18n` key holding **every** configured language's
full translation tree:

| | starter home | RFJ home |
|---|---|---|
| was, uncompressed | 33.5 KB | 77.4 KB |
| └ `i18n`, read by nothing | 16.3 KB | 40.4 KB |
| now, uncompressed | 18.7 KB | — |
| now, gzipped | **6.9 KB** | — |

`i18n` appeared in no Astro source and no built template. It is gone; `t` (the
request's language) stays. An app that needs another language on the client
should fetch it rather than ship it on every page.

`starter/tests/page_snapshots.rs` snapshots the payload's composition, so a
regression shows up as a diff in review.

## Content-Security-Policy

In production `script-src` names a per-request nonce instead of allowing
`'unsafe-inline'`. That is the difference between "an injected `<script>` runs"
and "an injected `<script>` is refused by the browser".

One middleware owns both halves — the policy header and the nonce in the body —
because a policy naming a nonce and a body carrying a different one is a broken
page. It applies to every HTML response: rendered pages, the themed error page,
and anything proxied from a theme dev server.

Which scripts get the nonce is decided on the template *source*, not on the
rendered page. When the theme's templates are loaded, every `<script>` tag in
them is marked with a per-process placeholder (`stamp_template_scripts`); the
middleware replaces only that placeholder with the request's nonce. A
`<script>` that reaches a page through a context value — a `| safe` of user
input, HTML built in a handler — carries no placeholder, gets no nonce, and is
refused by the browser. (Stamping the rendered output instead, as the framework
once did, gave an injected script the nonce as readily as the theme's own, and
the policy stopped nothing.) The placeholder never leaves the server: every
HTML response has it replaced, and renders without a request (`render_email`,
PDFs) strip it. A template added to `AppData::tera` by hand must go through
`stamp_template_scripts` for its scripts to run. JSON data blocks
(`type="application/json"`, including the page-props tag) are left unmarked —
they never execute.

- `style-src` keeps `'unsafe-inline'`. A nonce cannot cover `style="..."`
  attributes (those are `style-src-attr`), and Astro and Tailwind both emit them.
- Development keeps `'unsafe-inline'` and `'unsafe-eval'`: HMR needs both, and
  dev-server pages bypass the renderer that stamps nonces.
- A handler that sets its own policy is never overwritten — the uploads mount
  serves user files under `sandbox`, and replacing that would be stored XSS.

`tests/hardening_http.rs` asserts the policy and the body agree, that an
injected script gets no nonce, that nonces are never reused, and that the
uploads policy survives; `tests/csp_templates_http.rs` checks the same through
the production stack with a real theme and a rendered email.

## Configuration

`config::Config::from_env()` reads and validates the whole environment once, at
boot, and reports **every** problem together:

```
invalid configuration (3 problems):
  - DOMAIN is not set
  - PROTOCOL is `htps`; expected `http` or `https`
  - SMTP is partially configured: SMTP_PASS missing. Set all three or none.
```

Two failure modes this removes:

- **One error per boot.** Each setting used to be an `expect` that panicked on
  the first missing variable, so a fresh deployment was fixed by rebooting once
  per mistake.
- **Failures discovered by users.** SMTP was read at *send* time, so a typo in
  `SMTP_HOST` passed boot, passed every test, and surfaced weeks later as a
  password reset that silently did nothing. `EMAIL_VERIFICATION_ENABLED=true`
  without working SMTP is now a boot error too, rather than a registration flow
  that strands every new user unverified.

Secrets are `secrecy::SecretString`: no `Debug`, no `Display`, so `JWT_SECRET`
and `SMTP_PASS` cannot reach a log line or a telemetry backend by accident.
Reading one is an explicit `.expose_secret()` that shows up in review.

### Who is the client: `TRUSTED_PROXIES`

Every per-IP rate limit and the request span's `client.address` key on one
answer to "who sent this" (`rate_limiter::client_ip`). That answer used to be
the right-most `X-Forwarded-For` entry, else `X-Real-IP`, else the peer —
from **anyone**. A client that reached the app port directly therefore chose
its own bucket on every request, and with it an unlimited number of login
attempts.

Now the forwarding headers are read only when the TCP peer is one of the
operator's own proxies, listed in `TRUSTED_PROXIES`: comma-separated IPv4/IPv6
addresses and CIDR ranges, e.g.

```
TRUSTED_PROXIES=10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7
```

For such a peer, `X-Forwarded-For` is walked from the right (each proxy appends
the address it accepted the connection from), skipping entries that are
themselves trusted proxies; the first one that is not is the client. Anything
further left was written by that client and is never reached. Without a usable
entry it falls back to `X-Real-IP`, then to the peer; an entry that is not an
address stops the walk rather than stepping past it into client-written values.
IPv4-mapped IPv6 peers (`::ffff:10.0.0.2`) match IPv4 ranges, and IPv6 clients
are still bucketed per `/56`.

- **Unset trusts nobody** (the default, the safe direction): every request is
  keyed on its peer address.
- **An app behind a reverse proxy must set it** — the proxy's address, or the
  private ranges of the container network when the app port is not published
  (the line above). Otherwise every visitor arrives from the proxy's address
  and shares its buckets: twenty logins at once for the whole site, and anyone
  can spend any account's login attempts. That is an outage noticed on the
  first busy day, which is why it is the failure mode chosen over the silent
  hole it replaces.
- Never list addresses you do not control: a trusted peer can claim to be
  anyone.
- An entry that is neither an address nor a range is a boot error, reported
  with every other configuration problem.

## Health probes

| Route | Checks | Use |
|---|---|---|
| `GET /healthz` | nothing | liveness |
| `GET /readyz` | `SELECT 1` on the pool | readiness; `503` when it fails |
| `./app --healthcheck` | probes its own `/healthz`, exits 0/1 | Docker `HEALTHCHECK` |

Liveness deliberately touches nothing: a failing database should take the
instance out of rotation, not get the container killed and restarted, which fixes
nothing and drops the in-flight requests too.

The `--healthcheck` flag exists so the runtime image needs no `curl` — the image
is `debian-slim` plus `ca-certificates`, and an HTTP client carried solely to
answer `HEALTHCHECK` would be a package and its CVE stream for nothing.

Both probes log their access line at `debug`, not `info`; a probe every few
seconds would otherwise be most of a quiet service's log.

## Sessions

`AuthUser` used to run `SELECT sessions_valid_after` on **every** authenticated
request. That is now cached for 5 seconds (`moka`), which removes a pool
acquisition from the hot path of every request.

The cost is stated plainly: **every** write to `users.sessions_valid_after`, and
every user deletion, must be followed by
`auth::invalidate_session_cache(user_id)`, or revocation silently becomes
"revocation within 5 seconds". Prefer `auth::revoke_sessions(db, user_id)`, which
does both halves and cannot be half-called. The framework's six revocation
sites (logout, password reset, email change, role change, account deletion,
user deletion) all do this.

### The cache cannot roll back

A lookup reads the cutoff and *then* caches it. Formerly a lookup that read
the old cutoff just before a revocation could cache it just after the
revocation dropped the entry, and the revoked tokens worked for up to five more
seconds — "effective immediately" was not true under concurrency. Every
invalidation now bumps a generation counter; a lookup notes the generation
before its read and caches only if it is unchanged, under the same lock as the
bump. A lookup racing a revocation therefore skips caching (one extra read
later), and never caches a stale value. `a_lookup_that_raced_a_revocation_cannot_cache_the_old_cutoff`
replays the interleaving.

### Logout revokes

`/logout` used to clear the cookie and nothing else: the token itself stayed
valid until it expired, so a copy — from a shared machine, a proxy log, a
browser extension — kept working after "log out". Logout now calls
`revoke_sessions` when the request carries a session that is still accepted.

Revocation is a per-user cutoff, so **logging out ends the account's sessions
on every device**. There is no per-session revocation to offer instead. A token
that is already revoked cannot trigger it: someone holding a stolen,
since-revoked token cannot sign its owner out of the sessions they started
afterwards.

### A hole closed on the way

Writing this cache surfaced a pre-existing flaw. Revocation stamps
`sessions_valid_after` with the current second, and acceptance was
`claims.iat >= cutoff` — so **any token minted during the same second as a
password reset, role change or email change survived it**. It is now `>`, which
revokes that second entirely.

At one-second granularity there is no way to distinguish "issued just before" from
"issued just after" within the cutoff second, so the trade is unavoidable: a token
minted in that same second is now rejected even if it was issued after the
revocation. That fails closed instead of open. In practice a user takes more than
a second to get back through `/logout` and `/login`; if it happens they log in
again and succeed.

## Credentials at rest and in use

### Single-use tokens are stored hashed

Password-reset, email-verification and email-change links carry a random token
(now 256 bits, URL-safe base64). The `users` table used to store that token as
is, so a leaked database or backup was a list of working account-takeover
links. It now stores only the token's SHA-256 (`auth::hash_token`); a
presented token is hashed and compared. A fast hash is right here, unlike for
passwords: with 256 random bits there is no dictionary for a salt or a slow
hash to defeat. Expiry (24 h) and single use (the row's token is cleared when
consumed) are unchanged.

- **Tokens issued before the upgrade stop working** — the stored
  plaintext matches no hashed lookup. They expire within a day anyway; users
  request a new link.
- **Apps must not write `reset_token` themselves** (an app that creates an
  account for someone and mails a set-password link, say). A raw value in the
  column matches no link. `auth::issue_reset_token(db, user_id)` stores the
  hash and expiry and returns the raw token to put in the link
  (`{base_url}/reset-password?token=…`).

### Argon2 off the async workers

Argon2id here costs 19 MiB and two passes — tens of milliseconds of CPU in a
release build. The auth module used to run it inline on the actix worker, so
every login stalled every other connection on that worker for as long.
`auth::hash_password_async` / `verify_password_async` run it on Tokio's
blocking pool behind a process-wide semaphore of `min(cores, 4)` permits
(`MAX_CONCURRENT_HASHES`): more concurrent hashes than cores finish no sooner,
they only stack memory. The permit travels with the blocking task, so a client
that disconnects mid-login does not free a slot while its hash still runs.
They work on any Tokio runtime (an actix worker, a cron job) and fall back to
inline hashing outside one. Every framework path uses them, including the
dummy-hash verification that keeps a login for an unknown address as slow as a
wrong password. The blocking `hash_password` / `verify_password` remain for
synchronous code (the `--hash-password` flag).

### Auth rate limits

Per client address, everyone behind one NAT — an event's Wi-Fi — is one
client. The old one-request-per-10-seconds on login (and one reset mail an hour
on forgot-password) let one person in at a time. The limits are now sized for a
crowd per address, and login and forgot-password add a strict limit per
address **and** email, so guessing one account's password from one address
stays slow:

| Route | Per address | Per address + email |
|---|---|---|
| `POST /login` | 20 at once, then 1 / 3 s | 5 at once, then 1 / min |
| `POST /register` | 20 at once, then 1 / 15 s | — |
| `POST /forgot-password` | 10 at once, then 10 / h | 2 at once, then 1 / 15 min |
| `POST /reset-password` | 20 at once, then 1 / 3 s | — |

The per-account bucket is keyed by address too, so a stranger cannot lock a
user out by spending their attempts from elsewhere. It is checked before any
database or Argon2 work, and for unknown addresses as well, so it reveals
nothing about which accounts exist. `auth_rate_limiter()` itself keeps its
one-per-10-seconds for apps that use it.

### User administration cannot escalate

`users.write` used to stop only the admin role: a holder could give anyone —
itself included — any other role, `admin_settings.write` and all. Now an actor
may assign only a role whose permissions it holds itself (`Role::is_covered_by`;
an admin holds all), may not change its own role (not even an admin — that is
how an app loses its last one), and may not change or delete an account whose
current role carries a permission it lacks. A role name no role has is a `400`,
parsed with `Role::try_from_role_str`; `define_roles!` no longer contains an
`unreachable!()` that a crafted role string could reach, and a role set without
a `["none"]` role is a compile error instead.

## OpenAPI

`models::openapi::spec(info, reader)` builds an OpenAPI 3.0 document from the
model registry — every `#[model(api)]` endpoint `reader` may call, with the right
column names, types and nullability, and no chance of drifting from what the
endpoint returns. An anonymous visitor gets the `public_read` models only: a
schema names a model's columns (`private` ones included), so it is shown to who
may read the rows and nobody else.

`/api/docs` sets its own policy: scripts and styles from this site and the
pinned Swagger UI directory on the CDN (the source ends in `/` — without it the
source matches one exact URL and the page stays blank), no inline script (the
start-up code is `/api/docs.js`), and integrity hashes on the CDN files.

It describes generated routes only. `starter/src/services/api.rs` shows the
pattern for an app that also hand-writes endpoints: generated paths as the base,
hand-written ones merged in. The starter's `/api/products` is an *override*
(published rows only, different parameters), so its real contract differs from the
generated one and is spelled out.

## Supply chain

`deny.toml` at the repo root gates three things:

```bash
cargo install cargo-deny
cargo deny --manifest-path framework/Cargo.toml check
cargo deny --manifest-path starter/Cargo.toml   check
```

Its first run found five real problems, now fixed:

| Finding | Resolution |
|---|---|
| `rustls` TLS 1.3 handshake acceptance | updated to 0.23.45 |
| `rustls-webpki` panic on malformed CRL | updated to 0.103.15 |
| `h2` 0.4 unbounded empty DATA frames | updated to 0.4.19 |
| `dotenv` unmaintained for years | swapped for `dotenvy` |
| `jsonwebtoken`'s `rsa` (Marvin timing attack) | switched to the `aws_lc_rs` backend; the framework signs HS256 only, and aws-lc-rs was already in the tree |

Two are recorded as documented exceptions rather than silently allowed:

- **`h2` 0.3** — same DoS, reachable only through `actix-http 3.x`, which pins
  `h2 ^0.3`. actix-web negotiates HTTP/2 only over TLS and these apps serve plain
  HTTP behind a terminating proxy, so the code path is never entered. Re-check if
  an app ever binds TLS directly.
- **`actix-governor` is GPL-3.0-or-later.** See below.

### TLS is rustls throughout

`sqlx` uses `tls-none` (SQLite is a local file, so it never opens a TLS
connection), `lettre` uses rustls with the bundled webpki roots, and reqwest 0.13
already defaults to rustls. Nothing in the tree links OpenSSL, which is why
`starter/Dockerfile` no longer installs `pkg-config`, `libssl-dev` or `openssl`.
`cargo deny`'s `bans` section keeps it that way.

### The licence conflict, resolved

`cargo deny`'s first run found that **`actix-governor` is GPL-3.0-or-later** (its
`LICENSE` is the full GPLv3), while this framework publishes as
`MIT OR Apache-2.0`. Linking it unconditionally for the site-wide rate limiter
made the combined work — and every binary built on the framework — a GPLv3
derivative, contradicting the declared licence.

Fixed in **9.0.0**: `src/rate_limiter.rs` is now Actix middleware written
directly over [`governor`](https://docs.rs/governor), which is **MIT**. Only the
Actix glue was ever GPL; the algorithm was always in `governor`, and the
framework already supplied its own key extraction, which was most of that glue.
The `deny.toml` exception is gone, so a GPL crate reappearing is a failing check
rather than a footnote.

What the replacement does, and what it has to get right:

- **Buckets are shared across workers.** Actix builds the middleware stack once
  per worker thread, so a limiter created per worker would multiply the real
  limit by the worker count. `shared_limiter` hands out an `Arc` from a
  process-wide cache keyed by call site *and* rate — one bucket per endpoint per
  client, however many workers there are. `one_call_site_yields_one_shared_limiter`
  pins this.
- **Exemption is server-decided.** `RequestKey::key` returns `Ok(None)` to skip
  limiting, and the only implementation that does so matches the request path
  against a list fixed at boot. Nothing a client sends can produce an exempt key.
- **Key extraction failure rejects the request.** If no client address can be
  determined the request gets a 500, not a free pass — failing open would turn a
  transport misconfiguration into an unmetered endpoint.
- **The key store is pruned.** A keyed limiter grows one entry per distinct
  address, forever, which a scanner rotating addresses would turn into a slow
  leak. `retain_recent` runs at most once a minute, on the request path, and only
  drops buckets indistinguishable from fresh — so pruning can never grant extra
  allowance.
- **429 carries `Retry-After`**, rounded up, so a client obeying it does not
  retry straight into another refusal. The body is plain text: a rejected request
  must not cost a template render, which is the work being shed.

Verified against a running server: the configured burst is honoured and the next
request is refused with `Retry-After`, `/api` stays unmetered, and — now only
from a `TRUSTED_PROXIES` peer — a different `X-Forwarded-For` gets its own
bucket.

**Versions 8.1.0 and earlier still carry the GPL dependency.** Upgrading to
9.0.0 is what resolves it for a downstream binary.
