# Grants — permissions from data, scoped to rows

Since full_stack_engine 14.2. Opt-in: an app without a grants loader behaves
exactly as before.

## Why

`define_roles!` roles are fixed in code, and a role holds its permissions on
every row. That is right for most apps. It is not enough for an ERP sold to
many companies:

- **The customer defines the roles** ("Einkauf", "Lager"), not the developer.
- **A person's rights depend on the company or site.** For example, purchasing
  for company P and warehouse only at plant South. Rights from one assignment
  must not leak into another: the warehouse role at South gives no purchasing
  rights there.

Grants keep the code roles for what code decides (who is an administrator,
who has no access) and take everything else from the app's data.

## The pieces

| Piece | What it is |
|---|---|
| `FrameworkApp::grants(load)` | the app's loader: `async fn(Db, CurrentUser) -> AppResult<Grants>` |
| `Grants` / `Reach` | permission (exact or `"crm.*"`) → `Reach::Everywhere` or `Reach::at::<Scope>(id)` |
| `#[model(access_scope)]` | the model's rows are scopes a grant can name (a company) |
| `#[model(access_scope(within = col))]` | a scope inside another scope (a site of a company) |
| `#[model(scoped_by = col)]` | rows that belong to one scope (an invoice of a company) |
| `#[model(no_grants)]` | never grantable by data (the app's role and assignment tables) |
| `#[ui(create_only)]` | set on create, fixed afterwards (a site's company) |
| `grants::Catalog` | every grantable permission, for a role editor (`web::Data<Catalog>`) |
| `FrameworkApp::permissions([...])` | hand-written routes' permissions, added to the catalog |
| `CurrentUser::allowed_ids::<S>(db, p)` | the reach as ids, for hand-written queries |
| `AuthUser::current()` | the handler's user with its grants |
| `Tenancy::on_provision(hook)` | starter data for each new tenant (e.g. default roles) |

## What a grant reaches

The reach for permission *p* on scope model *S* is the set of rows of *S*
where the user holds *p*. Each case below has one result:

| Case | Result |
|---|---|
| Admin role (`"all"`), or the user's code role holds *p* | everywhere |
| A matching grant has `Reach::Everywhere` | everywhere |
| Grants name rows of *S* | those rows |
| *S* is `within` *P* | also every row of *S* inside the reach for *p* on *P* |
| No matching grant | nowhere |

So a company grant reaches the company and its sites. A site grant reaches
that one site, never the company's own rows.

Rows of a model get their access from its scope:

- **`scoped_by = col`**
  - *Reads:* lists, detail pages, the API, foreign-key dropdowns, related panels and link candidates show only rows whose `col` lies in the reach for `<base>.read`.
  - *Writes:* update, delete and actions need the stored row's `col` in the reach for `<base>.write`. Without it the edit page renders read-only, and the request is refused (404).
  - *Values:* on create and update, `col` may only take a value inside the write reach (`invalid_option`). The dropdown offers exactly those values, even without read permission on the scope model. A moved row is therefore checked at both ends.
- **`access_scope`**: the rows filter on their own id. Creating a new top-level scope row (a new company) needs the write grant everywhere.
- **`access_scope(within = col)`**: a scope row inside another scope. Its `col` works like a `scoped_by` column: a new site may only be created in a company the write grant reaches.
- **A nested model** (`parent = col`): reads follow the parent's visibility, writes need the parent row's write reach. Under a scoped parent it can't have its own `permission`.
- **Links** (`link = col`): adding and removing need the owner row's write reach.
- **No scope** (partners, items): a permission held anywhere reaches every row.

The route checks (`has_permission`, the sidebar, `require_permission`) ask
whether the permission is held anywhere. Which rows it reaches is always
decided per row.

## What data never grants

These are never granted by data. Admin rights stay in code:

- `users.*` (user administration);
- `admin_settings.*`;
- `all`, `none`;
- every permission of a `no_grants` model.

## Loading and revocation

- **When the loader runs:** at most once per request, for a signed-in user. The `AuthUser` / `CurrentUser` extractors and page rendering share that one result.
- **When it doesn't run:**
  - for admins, who reach everything anyway;
  - for the no-access role;
  - on the tenancy portal.
- **No caching:** nothing is cached across requests. A deleted assignment stops working on the next request. Scope expansions (the sites inside the granted companies) are memoized within the request.
- **Where it reads:** the loader gets the request's database, which is the tenant's with tenancy.

## Deleting rows other rows point at

Restrict foreign keys make "deactivate, don't delete" a database rule. A
delete that would break one is refused:

- after `before_delete`, which may remove dependants first;
- with 409 `{"ok":false,"error":"still_referenced","message":…}` for `DELETE`;
- with the edit form plus a general error for `POST …/delete`;
- not with a 500 page any more.

## Building a role editor

The framework doesn't own roles or assignments. They are the app's models,
since only the app knows its scopes. The app adds:

- a `Role`, its `RolePermission` rows and `RoleAssignment` rows, all `no_grants` and admin-only;
- a hand-written matrix page that offers `Catalog::groups()` and stores only what `Catalog::contains` accepts;
- a loader that maps each assignment's scope to a `Reach`.

beebix-erp is the reference: `src/access.rs` there.

## Compatibility

- Without `.grants(...)`, permission checks are unchanged.
- **Changed for every app:**
  - The generated code gains a few calls that return `true` straight away.
  - A delete that a restrict key would refuse is a 409 instead of a 500.
  - Read-only forms show related rows by title instead of by id.
- **Additions:**
  - `AuthUser` gets a private field. It was never meant to be built by hand.
  - `AppError::Conflict` is a new variant.
- **Versions:** fse-theme-default 0.7.1 uses `general_errors`, so it needs full_stack_engine 14.2.
