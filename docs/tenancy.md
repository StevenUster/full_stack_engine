# Tenancy

One app, many customers ("tenants", German: *Mandanten*), each with **its
own SQLite database** on **its own subdomain**, and **one login** that
reaches every tenant an account belongs to. Opt-in: an app without
`.tenancy(...)` behaves exactly as before.

```rust
FrameworkApp::new()
    .themes(themes())
    .configure(services::configure)
    .tenancy(Tenancy::subdomain::<AppRole>())   // instead of auth_module::module
    .models::<AppRole>()
    .migrator(sqlx::migrate!())
```

## The two kinds of site

| host | what it is | database |
|---|---|---|
| `DOMAIN` | the **portal**: register, log in, verify email, reset password, account settings (the auth module's flows), the list of the account's tenants, creating a tenant, accepting invitations; the operator's `/users` and `/admin/settings` | the platform database (`PLATFORM_DATABASE_URL`) |
| `<slug>.DOMAIN` | a **tenant**: everything the app declares — models, services, modules, API docs — plus `/users` (its members) | `TENANTS_DIR/<tenant id>.db`, created with the app's migrations |

The platform database holds the accounts (`users`, the auth module's column
contract, roles from `DefaultRole`: `user` for customers, `admin` for the
platform operator created from `ADMIN_EMAIL`), `tenants`, `tenant_members`
(which account is which profile in which tenant), `tenant_invites` and
`tenant_handoffs`. Its schema is embedded in the framework
(`framework/platform_migrations/`) and applied at boot.

Each tenant database is a normal app database. Its `users` table holds one
**profile** per member — the role in that tenant and the row the app's
foreign keys point at (`owner = user_id` works unchanged). A profile's
password is unusable: nobody logs in on a tenant host.

## Signing in once, for every tenant

1. A tenant's `/login` (where `AuthUser` sends anyone signed out) stores a
   random state in a host-only `SameSite=Lax` cookie and redirects to the
   portal's `/tenants/<slug>/open?state=…`.
2. The portal (signing in first if needed) checks the membership and issues
   a single-use ticket: random, stored as SHA-256 together with the hash of
   the state, valid for 60 seconds, bound to the tenant.
3. The tenant's `/auth/handoff?token=…` takes the ticket in one
   `DELETE … RETURNING`, compares the state with its cookie, checks the
   membership and the profile's role (not the no-access one), copies the
   account's email and name into the profile and starts the tenant's own
   session. Any failure goes to the portal's chooser with
   `?error=access_denied` — never back to `/login`, so nothing loops.

The chooser links to each tenant's `/login`, so every sign-in is started by
the tenant: a ticket fished out of a link can't sign anyone else in (it needs
the state cookie of the browser that asked for it).

Logging out of a tenant ends that tenant's session and continues to the
portal's `/logout`, which ends the account's session — and with it every
tenant session (see below).

## Security model

- **A database per tenant.** No query — generated or hand-written — can
  reach another tenant's rows: it runs against another file.
- **Sessions are bound to their site.** A tenant session's JWT carries the
  audience `t:<tenant id>`; tenant hosts require exactly theirs, and the
  portal (like an app without tenancy) refuses any token with an audience.
  Without it, a token copied from tenant A (profile 5) would be profile 5 of
  tenant B.
- **One revocation for everything.** A tenant session also names its portal
  account (`acc`) and must postdate the account's `sessions_valid_after`:
  portal logout, password reset, email change, account deletion and the
  operator's changes end every tenant session immediately. The revocation
  cache is keyed by `(site, user id)`, and invalidating a user id drops it
  on every site.
- **Host-only cookies.** Sessions never cross subdomains. Outside
  development the cookie is `__Host-token` (and the state cookie
  `__Host-fse_handoff`): a page on one subdomain can't plant a cookie that
  another reads.
- **Cross-origin writes are refused.** All subdomains of `DOMAIN` are the
  same *site*, so `SameSite=Strict` doesn't stop a page on one tenant's
  subdomain from posting to another's or to the portal. With tenancy every
  `POST`/`PUT`/`PATCH`/`DELETE` needs `Sec-Fetch-Site: same-origin|none` (or
  an `Origin` equal to its own origin).
- **`AppData::db` is closed.** It is an empty in-memory database with
  `PRAGMA query_only`: hand-written code that still uses `data.db` fails
  ("no such table") instead of reading the wrong data or creating a table
  every tenant would share. Use `req.db()`.
- **Invitations create nothing.** An invitation is a row (tenant, address,
  role) and a mail with a link to the portal. It is accepted there by a
  *verified* account with exactly that address; the response to the
  inviting admin is the same whether the address has an account or not.
  Outside development tenancy requires `EMAIL_VERIFICATION_ENABLED=true`, so
  nobody can register someone else's address and inherit their invitations.
- **Maintenance belongs to the operator.** The switch lives in the platform
  database; only the operator (on the portal) can turn it on and keep using
  the app. A tenant's admin administers that tenant only.
- **The host decides the site, not a header.** `X-Forwarded-Host` is only
  believed from `TRUSTED_PROXIES`. IP hosts, deeper subdomains and unknown
  slugs are 404 (`/healthz` and `/readyz` answer on any host).

## Self-service signup

`/tenants/new` (signed in to the portal): a name (1–100 characters) and a
subdomain — 3–40 of `[a-z0-9-]`, no `-` at either end, no `xn--`, none of the
reserved names (`www`, `api`, `admin`, `mail`, `autodiscover`, …). Limits:
the account's email must be verified, an account may create
`max_tenants_per_account` tenants (default 5), everyone together
`TENANT_SIGNUPS_PER_DAY` per day (default 50), plus a per-address rate
limit. The tenant is created `provisioning`, gets its database and the
founder's profile with the app's first admin role, and only then becomes
`active`; a failure removes the row and the files again. Ids are
`AUTOINCREMENT` and never reused.

Starter data every customer begins with — default roles, number ranges —
goes in `Tenancy::subdomain::<AppRole>().on_provision(|cx| async move { … })`:
it runs on the new database (`cx.db`, with `cx.slug` / `cx.name`) after the
migrations and the founder's profile, before the tenant becomes active. An
error fails the signup the same way (row and files removed, slug free
again). `TestApp::tenant` runs it too, so tests see the starter data.

## Members

A tenant's `/users` is the auth module's list, detail and role change on
the tenant's database, plus:

- **Invite** (`users.write`): address + a role the inviter holds itself;
  30 invitations per tenant per day.
- **Remove**: the profile stays (the app's rows keep pointing at it) but
  gets the no-access role, an address nobody owns and a revoked session;
  the membership is dropped. The last admin can't be removed, and an
  account that is a tenant's only admin can't be deleted.

## Configuration

| variable | default | |
|---|---|---|
| `DOMAIN` | — | the portal's host, port included in development (`app.localhost:8080`) |
| `PLATFORM_DATABASE_URL` | `sqlite:./data/platform.db` | must differ from `DATABASE_URL` and lie outside `TENANTS_DIR` |
| `TENANTS_DIR` | `./data/tenants` | one `<id>.db` per tenant |
| `TENANT_SIGNUPS_PER_DAY` | `50` | tenants created per day, everyone together |
| `DATABASE_URL` | — | stays the **schema** database of `fse migrate` and the compile-time query checks; not opened at runtime |
| `ADMIN_EMAIL` / `ADMIN_PASSWORD` | — | create the platform operator |

Boot refuses an app with tenancy that also registers `auth_module::module`,
has `on_startup` hooks (use `on_provision` for per-tenant starter data), or a
`page_context("settings")` (the portal's `/settings` is the account's).

## Operating it

- **DNS and TLS:** a wildcard record `*.DOMAIN` next to `DOMAIN`, and a
  wildcard certificate (Let's Encrypt needs the DNS-01 challenge for that —
  Traefik/Dokploy: a DNS provider in the certificate resolver).
- **Storage:** everything lives under `data/` (platform database and
  `tenants/`) — keep that volume. A backup is the files; one tenant's
  backup, restore, export or deletion is one file.
- **Migrations** run at boot for the platform and every active tenant. A
  tenant whose migration fails is logged and left out (served as unknown)
  until the next boot; the others keep working.
- **Cron jobs** get the closed pool; iterate `tenancy::tenants()` (each
  with `.db()` and `.base_url()`). **Commands** use `ctx.tenant_db(slug)`;
  `./app maintenance on|off` switches the platform's maintenance mode.

## Development

`DOMAIN=app.localhost:8080` — the portal at `http://app.localhost:8080`,
tenants at `http://<slug>.app.localhost:8080` (Chrome and Firefox resolve
`*.localhost` themselves). Use a subdomain of `localhost` rather than
`localhost` itself: then portal and tenants are the same site, as in
production.

## Testing

`TestApp` builds an app with tenancy on in-memory databases (the platform's
and one per tenant):

```rust
let app = TestApp::new(my_app::app()).await;
let acme = app.tenant("acme").await;                       // empty tenant
let anna = app.member(&acme, "anna@acme.test", AppRole::Clerk).await;
let res = app.get("/admin/notes").on(&acme).as_user(&anna).send().await;
let portal = app.account("anna@acme.test").await;          // portal session
let ops = app.operator("ops@platform.test").await;         // the operator
```

Requests go to the portal unless sent `.on(&tenant)`. `app.db` is the
platform database, `acme.db` the tenant's.

## Not there yet

- **Uploads:** `/uploads` isn't served on tenant hosts (it would need a
  directory per tenant).
- **Per-tenant startup hooks** and `page_context("settings")`.
- **Suspending or deleting a tenant**, an operator UI for tenants, custom
  domains per tenant, reporting across tenants.
- A tenant's `/settings` redirects to the portal's (the account's page);
  per-tenant settings would be the app's own pages.
