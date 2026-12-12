//! Reusable app modules — a module is one cargo crate that can carry
//! everything an app's `src/` carries: `#[model]` structs, hand-written
//! routes, cronjobs, commands, locale files, configuration and frontend
//! sources.
//!
//! The Rust side needs nothing beyond a dependency and one builder call:
//! `#[model]` structs in the module crate register themselves through the
//! same `inventory` path as app models (linking the crate is enough — and
//! the `FrameworkApp::module` call guarantees it's linked), while
//! everything else is contributed through the [`ModuleDef`] the module
//! exposes from a `pub fn module() -> ModuleDef`. Apps enable modules with
//! `fse module add`, which lists them in `fse.toml` for
//! [`crate::modules!`].
//!
//! Layering everywhere puts the app in charge:
//! - routes: app > modules (registration order) > generated CRUD,
//! - locales: framework < modules < app (deep-merged per language),
//! - page contexts and context injectors: modules first, the app's last
//!   (its keys win),
//! - commands: an app command shadows a module's of the same name,
//! - frontend pages: app > theme > modules (see the fse-ssr integration; the
//!   `fse` CLI copies a module's frontend sources into `.fse/modules/`
//!   for the app's Astro build).
//!
//! Module handlers can't name the app's role type, so they take
//! [`crate::models::CurrentUser`] as an extractor (or `Option<CurrentUser>`
//! for public pages) and ask it `has_permission(...)`.
//!
//! Database schema: a module ships its `.fse/schema.json` snapshot inside
//! the crate; the app's `fse migrate` merges it with the app's own tables,
//! so migrations stay app-local, ordered and reviewable.

use std::sync::Arc;

use actix_web::web;
use include_dir::Dir;
use serde::de::DeserializeOwned;
use sqlx::SqlitePool;
use tokio_cron_scheduler::JobScheduler;

type BoxedResult =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>>>;

/// A module's async cronjob installer. A plain `fn` (not a boxed closure) so
/// a `ModuleDef` can be built in const/static contexts.
pub type ModuleCronFn = fn(JobScheduler, SqlitePool) -> BoxedResult;

/// A module's async boot hook — the module equivalent of
/// [`crate::FrameworkApp::on_startup`]. A plain `fn` for the same reason as
/// [`ModuleCronFn`].
pub type ModuleStartupFn = fn(SqlitePool) -> BoxedResult;

/// A command's body. A capture-less closure coerces to it:
/// `|ctx| Box::pin(import(ctx))`.
pub type CommandFn = fn(CommandCtx) -> BoxedResult;

/// A task run as `./app <name> [args...]` (or `cargo run -- <name> ...`)
/// instead of serving — imports, cleanups, one-off fixes. What a separate
/// `src/bin/*.rs` is for an app, but available to modules too, and with
/// the app fully set up: migrations applied, startup hooks run, templates
/// and translations loaded. `./app help` lists every command.
#[derive(Clone, Copy)]
pub struct Command {
    pub name: &'static str,
    /// One line for `./app help`.
    pub about: &'static str,
    pub run: CommandFn,
}

/// What a [`Command`] gets: the same [`crate::AppData`] a request handler
/// has (database, config, templates, translations, mail settings), the
/// modules' configurations and the arguments after the command's name.
pub struct CommandCtx {
    pub data: web::Data<crate::AppData>,
    pub args: Vec<String>,
    pub(crate) configs: Vec<ParsedConfig>,
    /// The tenants, in an app with tenancy.
    pub(crate) tenancy: Option<Arc<crate::tenancy::registry::TenantRegistry>>,
    /// The audit log, when the app has one.
    pub(crate) audit: Option<Arc<crate::audit::Audit>>,
}

impl CommandCtx {
    /// The app's database. In an app with tenancy this is a closed, empty
    /// database (every tenant has its own): use [`CommandCtx::tenant_db`].
    #[must_use]
    pub fn db(&self) -> &SqlitePool {
        &self.data.db
    }

    /// The database of tenant `slug`, in an app with tenancy — for a command
    /// like `./app import acme orders.csv`.
    ///
    /// # Errors
    ///
    /// When the app has no tenancy or `slug` is no active tenant.
    pub async fn tenant_db(&self, slug: &str) -> crate::error::AppResult<SqlitePool> {
        let registry = self
            .tenancy
            .as_ref()
            .ok_or_else(|| crate::error::AppError::BadRequest("this app has no tenancy".into()))?;
        registry
            .get(slug)
            .await?
            .map(|tenant| tenant.db.clone())
            .ok_or_else(|| crate::error::AppError::NotFound(format!("no tenant `{slug}`")))
    }

    /// Where the framework's own settings live: the platform database with
    /// tenancy, the app's otherwise.
    pub(crate) fn platform_db(&self) -> &SqlitePool {
        self.tenancy
            .as_ref()
            .map_or(&self.data.db, |registry| &registry.platform)
    }

    /// A module's configuration (see [`ModuleDef::config`]) — what a
    /// handler takes as `web::Data<T>`.
    #[must_use]
    pub fn config<T: Send + Sync + 'static>(&self) -> Option<web::Data<T>> {
        self.configs
            .iter()
            .find_map(|c| c.value.downcast_ref::<web::Data<T>>().cloned())
    }
}

/// The enabled modules as `(package, name)`, in order — in the app data, for
/// grouping the sidebar by module.
#[derive(Clone, Default)]
pub struct EnabledModules(pub Arc<Vec<(String, String)>>);

/// A module's parsed configuration: installed as app data for handlers,
/// and kept type-erased for [`CommandCtx::config`].
#[derive(Clone)]
pub(crate) struct ParsedConfig {
    pub(crate) install: Arc<dyn Fn(&mut web::ServiceConfig) + Send + Sync>,
    value: Arc<dyn std::any::Any + Send + Sync>,
}

type ConfigParser = fn(&str) -> Result<ParsedConfig, String>;

fn parse_config<T: DeserializeOwned + Send + Sync + 'static>(
    raw: &str,
) -> Result<ParsedConfig, String> {
    let value: T = toml::from_str(raw).map_err(|e| e.message().to_string())?;
    let data = web::Data::new(value);
    Ok(ParsedConfig {
        value: Arc::new(data.clone()),
        install: Arc::new(move |cfg: &mut web::ServiceConfig| {
            cfg.app_data(data.clone());
        }),
    })
}

/// Everything one module contributes at runtime. Constructed by the module
/// crate's `pub fn module() -> ModuleDef` and handed to
/// [`crate::FrameworkApp::module`] (normally through
/// [`crate::FrameworkApp::modules`] and [`crate::modules!`]).
#[non_exhaustive]
pub struct ModuleDef {
    /// Unique short name — also the folder the CLI extracts the module's
    /// frontend sources into (`.fse/modules/<name>/`).
    pub name: &'static str,
    /// Hand-written routes (the module's `services/`). Registered after the
    /// app's routes (app wins on conflict) and before generated CRUD (a
    /// module can override the generated endpoints of its own models).
    pub routes: Option<fn(&mut actix_web::web::ServiceConfig)>,
    /// Locale files, layered between the framework's and the app's.
    pub locales: Option<&'static Dir<'static>>,
    /// Scheduled jobs, started alongside the app's own.
    pub cronjobs: Option<ModuleCronFn>,
    /// Runs once after migrations and before the server binds, for setup a
    /// module needs against the real database — the auth module seeds the
    /// first admin account here. Module hooks run before the app's
    /// [`crate::FrameworkApp::on_startup`], so the app can rely on what they
    /// created.
    pub on_startup: Option<ModuleStartupFn>,
    /// The cargo package the module came from and its `[modules.<package>]`
    /// table from the app's `fse.toml` (TOML, empty without one) — set by
    /// [`crate::modules!`].
    pub app_config: Option<(&'static str, &'static str)>,
    /// Extra context for templates — see [`ModuleDef::page_context`].
    pub page_contexts: crate::PageContexts,
    /// Adds keys to every rendered page — see
    /// [`ModuleDef::context_injector`].
    pub context_injector: Option<Arc<crate::ContextInjectorFn>>,
    /// Paths the site-wide rate limiter skips, added to the app's.
    pub rate_limit_exempt_prefixes: Vec<String>,
    /// `OpenAPI` paths of the module's hand-written API routes.
    pub api_paths: Option<serde_json::Value>,
    /// Permissions the module's hand-written routes check.
    pub permissions: Vec<&'static str>,
    /// Modules that must be enabled too, by name or package.
    pub depends_on: Vec<&'static str>,
    /// Commands (`./app <name>`).
    pub commands: Vec<Command>,
    /// Has theme sources (pages, components, slots) that the app's active
    /// theme must be built with — set by [`crate::modules!`].
    pub has_theme: bool,
    config: Option<ConfigParser>,
}

impl ModuleDef {
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            routes: None,
            locales: None,
            cronjobs: None,
            on_startup: None,
            app_config: None,
            page_contexts: crate::PageContexts::default(),
            context_injector: None,
            rate_limit_exempt_prefixes: Vec::new(),
            api_paths: None,
            permissions: Vec::new(),
            depends_on: Vec::new(),
            commands: Vec::new(),
            has_theme: false,
            config: None,
        }
    }

    #[must_use]
    pub fn routes(mut self, routes: fn(&mut actix_web::web::ServiceConfig)) -> Self {
        self.routes = Some(routes);
        self
    }

    #[must_use]
    pub fn locales(mut self, locales: &'static Dir<'static>) -> Self {
        self.locales = Some(locales);
        self
    }

    #[must_use]
    pub fn cronjobs(mut self, cronjobs: ModuleCronFn) -> Self {
        self.cronjobs = Some(cronjobs);
        self
    }

    #[must_use]
    pub fn on_startup(mut self, on_startup: ModuleStartupFn) -> Self {
        self.on_startup = Some(on_startup);
        self
    }

    /// Set by [`crate::modules!`]: the module's package name and its config
    /// table from the app's `fse.toml`.
    #[doc(hidden)]
    #[must_use]
    pub fn app_config(mut self, package: &'static str, config: &'static str) -> Self {
        self.app_config = Some((package, config));
        self
    }

    /// Set by [`crate::modules!`]: the module has theme sources.
    #[doc(hidden)]
    #[must_use]
    pub fn has_theme(mut self) -> Self {
        self.has_theme = true;
        self
    }

    /// The module's configuration: the app's `[modules.<package>]` table in
    /// `fse.toml`, deserialized into `T` at boot — a bad value stops the
    /// boot with the module's name, and so does a config table for a module
    /// that declares none. Handlers read it as `web::Data<T>`. Give the
    /// fields `#[serde(default)]` so the table stays optional.
    ///
    /// ```ignore
    /// #[derive(serde::Deserialize, Default)]
    /// #[serde(default)]
    /// pub struct ContactsConfig { pub csv_delimiter: String }
    ///
    /// ModuleDef::new("contacts").config::<ContactsConfig>()
    /// // in a handler: cfg: web::Data<ContactsConfig>
    /// ```
    #[must_use]
    pub fn config<T: DeserializeOwned + Send + Sync + 'static>(mut self) -> Self {
        self.config = Some(parse_config::<T>);
        self
    }

    /// Context for every render of `template`, including pages other
    /// modules or the app render — the module counterpart of
    /// [`crate::FrameworkApp::page_context`]. The app's providers merge
    /// after the modules', so its keys win.
    #[must_use]
    pub fn page_context<F, Fut>(mut self, template: &'static str, provider: F) -> Self
    where
        F: Fn(actix_web::HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::AppResult<serde_json::Value>> + 'static,
    {
        self.page_contexts.add(template, provider);
        self
    }

    /// Adds keys to the context of every rendered page — the module
    /// counterpart of [`crate::FrameworkApp::global_context_injector`]. Runs
    /// after the framework's (`nav`, `user`) and before the app's.
    #[must_use]
    pub fn context_injector<F>(mut self, f: F) -> Self
    where
        F: Fn(&actix_web::HttpRequest, &mut serde_json::Value) + Send + Sync + 'static,
    {
        self.context_injector = Some(Arc::new(Box::new(f)));
        self
    }

    /// Path prefixes the site-wide rate limiter skips — see
    /// [`crate::FrameworkApp::rate_limit_exempt_prefixes`].
    #[must_use]
    pub fn rate_limit_exempt_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rate_limit_exempt_prefixes
            .extend(prefixes.into_iter().map(Into::into));
        self
    }

    /// `OpenAPI` paths of the module's hand-written API routes, in
    /// [`crate::models::openapi::ApiDocs::paths`] shape. Merged into the
    /// app's `/api/openapi.json` (when the app publishes one), below the
    /// app's own entries.
    #[must_use]
    pub fn api_paths(mut self, paths: serde_json::Value) -> Self {
        self.api_paths = Some(paths);
        self
    }

    /// Permissions the module's hand-written routes check (the generated
    /// ones of its models are `<table>.read`/`.write`). The app's roles grant
    /// them in `define_roles!`; at boot, one no role but the admin has is
    /// logged as a warning.
    #[must_use]
    pub fn permissions<I>(mut self, permissions: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.permissions.extend(permissions);
        self
    }

    /// Modules that must be enabled too (by module name or cargo package);
    /// boot fails otherwise. `fse module add` checks the same through the
    /// module's `fse.toml` `[module] depends`.
    #[must_use]
    pub fn depends_on<I>(mut self, modules: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.depends_on.extend(modules);
        self
    }

    /// A command, run as `./app <name> [args...]` — see [`Command`].
    ///
    /// ```ignore
    /// .command("import-contacts", "Import contacts from a CSV file", |ctx| {
    ///     Box::pin(import(ctx))
    /// })
    /// ```
    #[must_use]
    pub fn command(mut self, name: &'static str, about: &'static str, run: CommandFn) -> Self {
        self.commands.push(Command { name, about, run });
        self
    }

    /// The module's config, parsed — `Ok(None)` when it declares none and
    /// the app configures none.
    pub(crate) fn resolve_config(&self) -> Result<Option<ParsedConfig>, String> {
        let (package, raw) = self.app_config.unwrap_or((self.name, ""));
        match self.config {
            Some(parse) => parse(raw).map(Some).map_err(|e| {
                format!(
                    "module `{}`: [modules.{package}] in fse.toml: {}",
                    self.name,
                    e.trim()
                )
            }),
            None if raw.trim().is_empty() => Ok(None),
            None => Err(format!(
                "module `{}` takes no configuration, but fse.toml has [modules.{package}]",
                self.name
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    struct ShopConfig {
        #[allow(dead_code)]
        currency: String,
    }

    #[test]
    fn config_is_validated_with_the_module_name() {
        let shop = || ModuleDef::new("shop").config::<ShopConfig>();
        assert!(shop().resolve_config().unwrap().is_some());
        assert!(
            shop()
                .app_config("fse-shop", "currency = \"EUR\"\n")
                .resolve_config()
                .is_ok()
        );
        let err = shop()
            .app_config("fse-shop", "currency = 3\n")
            .resolve_config()
            .err()
            .unwrap();
        assert!(
            err.contains("module `shop`") && err.contains("[modules.fse-shop]"),
            "{err}"
        );
        let err = shop()
            .app_config("fse-shop", "curency = \"EUR\"\n")
            .resolve_config()
            .err()
            .unwrap();
        assert!(err.contains("curency"), "{err}");

        // No config declared: fine without a table, an error with one.
        assert!(ModuleDef::new("crm").resolve_config().unwrap().is_none());
        let err = ModuleDef::new("crm")
            .app_config("crm", "x = 1\n")
            .resolve_config()
            .err()
            .unwrap();
        assert!(err.contains("takes no configuration"), "{err}");
    }
}
