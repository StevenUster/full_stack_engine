# Starter

The reference app for **full_stack_engine** — what a finished app looks
like: almost everything is declared by the `#[model]` structs in
`src/models/`; `src/services/` holds only the one flow a model can't express.

**Agents and developers: read [`AGENTS.md`](./AGENTS.md)** — the complete
guide (workflow, every model option and hook, security rules, testing).
For a blank new app instead of this showcase, run `fse new <name>`.

```bash
cp .example.env .env        # set JWT_SECRET (≥ 32 chars)
(cd themes/starter && bun install && bun run build)
fse migrate
cargo test
cargo run --bin dev         # backend + theme dev server
```

---

## What's in it

| feature | how |
|---|---|
| Auth: login, registration, email verification, password reset, settings, user admin (`/users`) | `.module(auth_module)` — no auth code in the app |
| Roles `Admin`, `Manager`, `User`, `None` | `define_roles!` in `src/lib.rs` |
| Products admin `/admin/products`: search, status filter, validation (`min`, `max`), slug derived from the name, formatted price/date | `src/models/product.rs` |
| Public catalog `/products`, `/products/{slug}` and JSON API `/api/products` — published products only | `public_read` + `api` + the `public_scope` hook on `Product` |
| Orders admin `/admin/orders`: product and customer by name, *Fulfill*/*Cancel* buttons on pending orders | `src/models/order.rs` — relations with `#[ui(list)]`, `actions(...)` + `can_act` |
| Customers order a published product, see `/my-orders`, cancel their own pending order | `src/services/orders.rs` — the custom-flow example |
| OpenAPI document + Swagger UI at `/api/docs` | `.api_docs(...)`, generated from the `api` models |
| Child theme: own catalog pages, extra sidebar links, recolored palette | `themes/starter/` (parent: `fse-theme-default`), active via `[themes]` in `fse.toml` |
| English + German | `locales/*.json` (framework texts built in) |
| Tests over the production stack | `tests/` with `TestApp` |

Run `cargo run -- --routes` to see every generated route and the permission
it needs.

---

## Deployment

Commit the query cache (`fse migrate` refreshes it; `fse prepare` after
editing a query only):

```bash
fse prepare
```

Build the image:

```bash
VERSION=$(grep "^version =" Cargo.toml | cut -d '"' -f 2)
podman build -t ghcr.io/stevenuster/full_stack_engine:latest -t ghcr.io/stevenuster/full_stack_engine:$VERSION .
```

Push the image to ghcr.io:

```bash
VERSION=$(grep "^version =" Cargo.toml | cut -d '"' -f 2)
podman push ghcr.io/stevenuster/full_stack_engine:latest
podman push ghcr.io/stevenuster/full_stack_engine:$VERSION
```

### Monitoring

[`observability/`](observability/README.md) is a ready-to-run Grafana stack
for this app — traces, request/error/latency dashboards and an error alert. It
is a separate `docker compose` deployment; start it anywhere the app can reach
and set two variables on the app:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=https://otel.example.com
OTEL_EXPORTER_OTLP_HEADERS=authorization=Bearer%20<OTLP_TOKEN>
```

## Development

### Hot Reloading (Dev Mode)

**Prerequisite:** [Bun](https://bun.sh/), the JavaScript runtime for the
Astro frontend (`curl -fsSL https://bun.sh/install | bash`). The backend's
hot reload is built into the framework — no `cargo-watch` needed.

Make sure your `.env` file has:

```
ENV=dev
```

Then run the development server (starts both the Rust backend and the active theme's Astro dev server; builds every theme in `themes/` once if it has never been built). The backend is rebuilt and restarted whenever `src/`, `migrations/`, `locales/`, `modules/`, `.sqlx/`, `Cargo.toml`, `fse.toml` or `.env` change; a failed build leaves the last good one running:

```bash
cargo run --bin dev
```

Press Ctrl+C to stop both servers

Alternatively, run them separately in two terminals:

```bash
# Terminal 1: Rust backend (restart it yourself after a change)
cargo run

# Terminal 2: the active theme's dev server
cd themes/starter
bun dev
```

### Database migrations

Never written by hand. Change a struct in `src/models/`, then:

```bash
cargo install fse-cli      # once
fse migrate                # diff the models, write + apply a migration, refresh .sqlx/
fse migrate --dry-run      # preview only
```

Pending migrations also run automatically when the app boots.

## Keep everything up to date

### Rust toolchain

```bash
rustup self update
```

```bash
rustup update stable
```

### Bun

```bash
bun upgrade
```

### NPM Packages

```bash
bun update
```

### Astro

```bash
bun x @astrojs/upgrade
```

### Rust crates

```bash
cargo install cargo-edit
cargo upgrade
```
