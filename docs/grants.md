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
| `#[model(scoped_through = Child)]` | rows that belong to one or more scopes through a nested model with one row per scope (an item several companies use) |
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
- **A nested model with a scope of its own** (`parent = col, scoped_by = col2`): visible when the parent is visible *and* its `col2` lies in the read reach; changed, deleted and created under its own `col2` and the write reach — not the parent's.
- **`scoped_through = Child`** (see below): visible through any of its scope rows, changeable only through all of them.
- **Links** (`link = col`): adding and removing need the owner row's write reach.
- **No scope** (partners): a permission held anywhere reaches every row.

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

## Rows in more than one scope (`scoped_through`)

An item master used by several companies: the item is shared, each
company has its own part of it (active there, later its prices). The
nested model holds one row per scope:

```rust
#[model(scoped_through = ItemCompany)]
pub struct Item { pub id: i64, /* number, name, unit … */ }

#[model(parent = item_id, scoped_by = legal_entity_id, path = "companies")]
#[orm(unique(item_id, legal_entity_id))]
pub struct ItemCompany {
    pub id: i64,
    #[orm(references(Item, on_delete = cascade))]
    pub item_id: i64,
    #[orm(references(LegalEntity, on_delete = restrict))]
    #[ui(list, create_only)]
    pub legal_entity_id: i64,
    #[orm(default = true)]
    pub active: bool,
}
```

| | `Item` | `ItemCompany` |
|---|---|---|
| read | one of its scope rows in the read reach | its parent visible and its own scope in the read reach |
| update, delete, actions, links | **every** scope row in the write reach | its own scope in the write reach |
| create | the form names the first scope (write reach) | parent visible, scope in the write reach; the same scope twice is `not_unique` |
| delete | cascades its scope rows | refused for the last one: 409 `last_scope_row` |

- Both read and write with the parent's permission base (`items.read` /
  `items.write`); the child can't declare its own.
- **Creating** an item inserts the item and its first scope row in one
  `BEGIN IMMEDIATE` transaction: both or neither. The create form gets the
  child's scope column as a required select (label
  `models.items.fields.legal_entity_id`); the item can't have a column of
  that name itself. The child's other NOT NULL columns need defaults — a
  compile error says so. Afterwards run the item's `after_save` and
  `RowSaved`, then the child's; the child's `before_save` and `can_create`
  don't run for that first row.
- **Reads are subqueries** (`id IN (SELECT item_id FROM item_companies
  WHERE …)`), so visibility doesn't depend on how many items there are.
- **Hand-written writes** (seeders, imports) insert the first scope row in
  the same transaction; `ItemCompany::delete` / `delete_rows!` skip the
  last-row guard — `delete_as` keeps it.
- `public_read` / the public API of such a model show every row, like any
  public model.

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
