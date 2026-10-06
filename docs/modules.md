# Modules

A module is a cargo crate that adds a feature to an app — models, routes,
pages, translations, settings, commands, jobs — and is written exactly like
the app's own `src/`. Apps install modules with one command; which modules
an app has is decided before compiling (one binary, one set of modules).

The guide for writing and using them is section 12 of
[`starter/AGENTS.md`](../starter/AGENTS.md); the example is
[`starter/modules/contacts`](../starter/modules/contacts). This page is the
reference: what each piece does and where it lives. The design and its
history are in [modules-plan.md](modules-plan.md).

## Installing

| Command | Effect |
|---|---|
| `fse module new <name>` | scaffolds `modules/<name>/`, then enables it like `add` |
| `fse module add <source>` | `cargo add` (crates.io `name[@version]`, `git-url [--tag/--branch/--rev]`, or a folder), workspace membership for a folder inside the app, `[modules] enabled` in `fse.toml`, `fse sync`, and a dry run of the tables it brings |
| `fse module remove <name>` | `cargo remove`, drops it from `enabled` and its `[modules.<name>]`; its tables move to the snapshot's `retained` list, so no migration ever drops them and adding it again doesn't re-create them |
| `fse module list` | enabled modules with version, source and dependencies |
| `fse sync` | rewrites `.fse/modules/` (also run by add/remove) |

`add` refuses a crate without `[module]` in its `fse.toml` and a module
whose `[module] depends` aren't enabled yet; Cargo.toml and Cargo.lock are
then left byte-for-byte as they were. `remove` refuses while another
enabled module depends on it.

```toml
# the app's fse.toml
[modules]
enabled = ["contacts", "shop"]     # priority order; dependencies first

[modules.shop]                     # that module's config
currency = "EUR"
```

```rust
// the app's app() — written once, never edited to install a module
FrameworkApp::new()
    .module(full_stack_engine::auth_module::module::<AppRole>())
    .modules(full_stack_engine::modules!())
```

`modules!()` reads `fse.toml` at compile time and expands to each module's
`module()` with its config. It fails to compile when `.fse/modules/` doesn't
match `enabled` or `Cargo.lock`'s versions — run `fse sync`.

## Generated files

| File | Written by | Read by |
|---|---|---|
| `.fse/schema.json` (app) | `fse migrate` | `fse migrate` (the diff); holds `retained` tables |
| `<module>/.fse/schema.json` | the app's `fse migrate` for a local module; shipped by a published one | the app's `fse migrate` |
| `.fse/external.json` (app and each local module) | `fse migrate` | the ORM macros: tables of other crates, with their struct paths |
| `<module>/.sqlx/` | `fse prepare` (also run by `fse migrate`) | sqlx, when the module compiles as a dependency of another app |
| `.fse/modules/modules.json` | `fse sync` | fse-ssr (theme build), `modules!()` (staleness check) |
| `dist/theme.json` `modules` | fse-ssr | the framework at boot |

Commit all of them. A module inside the app folder is read in place by the
theme build; any other module's `theme/` and `locales/` are copied next to
the index, so Docker's theme stage needs only `.fse/` and `modules/`.

## What a `ModuleDef` contributes

| Builder | Like the app's | Layering |
|---|---|---|
| `#[model]` structs (no call) | `src/models/` | registered once the crate is linked |
| `.routes(fn)` | `.configure` | app routes > module routes > generated CRUD |
| `.locales(&DIR)` | `.locales` | framework < modules < app |
| `.config::<T>()` | env config | `[modules.<package>]`, validated at boot |
| `.page_context(tpl, f)` | `.page_context` | modules first, the app's keys win |
| `.context_injector(f)` | `.global_context_injector` | nav → modules → app |
| `.rate_limit_exempt_prefixes` | same | added to the app's |
| `.api_paths(json)` | `ApiDocs::paths` | merged under the app's |
| `.permissions([..])` | — | boot warning when only the admin has one |
| `.depends_on([..])` | — | boot error when missing |
| `.command(name, about, f)` | `.command` | the app's shadows a module's |
| `.cronjobs(f)` / `.on_startup(f)` | same | modules before the app |

Handlers take `CurrentUser` (the module can't name `AppRole`) and
`web::Data<Config>`. Commands run as `./app <name> [args]` after the normal
boot, get `CommandCtx` (`data`, `args`, `config::<T>()`), and are listed by
`./app help`.

## Across modules

- **ORM:** `references(X)`, `include: [x]`, `find!/insert!/update!/count!`
  on another crate's struct work as within one crate, via
  `.fse/external.json`. A module sees the tables of the modules it depends
  on and the app's contract tables (`[orm.required_columns]`, i.e. `users`),
  which it can reference but not name. Two models with one struct name fail
  the boot check; prefix module tables (`crm_contacts`).
- **Related panels:** a generated record page lists the rows of every model
  pointing at it (first 10, permission and scope applied).
- **Events:** `events::emit(&db, &e)` / `#[on_event]`; `RowSaved` and
  `RowDeleted` from the generated CRUD.
- **Permissions:** `"crm.*"` in `define_roles!`.
- **Sidebar:** `nav_groups`, one group per module.

## Theme

A module's `theme/` holds `src/pages`, `src/components`,
`src/slots/<slot>/*.astro` and `public/`. The app's active theme builds it
in, between itself and its parents: pages theme > modules > parents; a
module file at a parent's `src/` path overrides it; `@theme/...` is the
most specific layer's file; `public/` is served at `/modules/<package>/`;
module locales join the `t.*` types; module sources join Tailwind's
`@source`. Slots of the default theme: `sidebar-links`,
`settings-sections`, `head`, `dashboard`, `record-panels`.

The built `theme.json` lists the modules built in; boot fails when an
enabled module with a `theme/` is missing (rebuild the theme). An app
without a theme of its own needs one extending `fse-theme-default` for
module pages.

## Testing

In the app, `TestApp::new(app())` covers its modules. A module tests itself
with `TestApp::with_tables(app, &[external_json, schema_json])` — a database
made from its snapshots, no migrations — and `run_command`.
