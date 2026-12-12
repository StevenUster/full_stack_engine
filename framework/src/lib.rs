#![deny(warnings, unused_imports, dead_code, clippy::all, clippy::pedantic)]

use actix_web::{
    App, HttpMessage, HttpResponse, HttpServer,
    body::MessageBody,
    dev::{Service as _, ServiceResponse},
    http::StatusCode,
    middleware::{DefaultHeaders, ErrorHandlerResponse, ErrorHandlers, NormalizePath},
    web,
};
use dotenvy::dotenv;
use include_dir::Dir;
use sqlx::sqlite::SqlitePool;
use std::{env, fs};
use tera::{Context, Tera};
use tokio_cron_scheduler::JobScheduler;
use tracing::{debug, error, info, warn};
use tracing_actix_web::{RequestId, TracingLogger};

pub mod audit;
pub mod auth;
pub mod auth_module;
pub mod config;
pub mod cron;
pub mod dev;
pub mod error;
pub mod events;
pub mod filters;
pub mod forms;
pub mod grants;
pub mod i18n;
pub mod mail;
pub mod maintenance;
pub mod models;
pub mod modules;
pub mod observability;
#[cfg(feature = "pdf")]
pub mod pdf;
pub mod prelude;
pub mod qr;
pub mod rate_limiter;
pub mod roles;
pub mod settings;
pub mod structs;
pub mod tenancy;
pub mod testing;
pub mod text;
pub mod themes;
pub mod uploads;

// Re-exported because the code emitted by `#[model]` submits its
// registration through `::full_stack_engine::inventory::submit!` — apps never
// need their own `inventory` dependency.
pub use inventory;

/// The app's enabled modules from `fse.toml` `[modules] enabled`, as
/// `Vec<modules::ModuleDef>` for [`FrameworkApp::modules`]. See the macro's
/// documentation.
pub use full_stack_engine_macros::modules;
/// Registers an async function as an event listener — see [`events`].
pub use full_stack_engine_macros::on_event;
/// Every theme in the app's `themes/` folder, embedded, with the active one
/// from `fse.toml` — a [`themes::ThemeSet`]. See the macro's documentation.
pub use full_stack_engine_macros::themes;

pub type ContextInjectorFn =
    Box<dyn Fn(&actix_web::HttpRequest, &mut serde_json::Value) + Send + Sync + 'static>;

/// A [`FrameworkApp::page_context`] provider, boxed.
pub type PageContextFn = dyn Fn(
        &actix_web::HttpRequest,
    ) -> futures::future::LocalBoxFuture<'static, error::AppResult<serde_json::Value>>
    + Send
    + Sync;

/// Every [`FrameworkApp::page_context`] provider, by template name. Kept in
/// the app's data as its own entry (not an [`AppData`] field), so apps and
/// tests that build `AppData` by hand are unaffected.
#[derive(Default, Clone)]
pub struct PageContexts(
    std::collections::HashMap<&'static str, Vec<std::sync::Arc<PageContextFn>>>,
);

impl PageContexts {
    /// Registers `provider` for `template` — what
    /// [`FrameworkApp::page_context`] does. Public for apps and tests that
    /// assemble an actix `App` by hand: put the result in its app data
    /// (`.app_data(web::Data::new(contexts))`).
    pub fn add<F, Fut>(&mut self, template: &'static str, provider: F)
    where
        F: Fn(actix_web::HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = error::AppResult<serde_json::Value>> + 'static,
    {
        let boxed: std::sync::Arc<PageContextFn> =
            std::sync::Arc::new(move |req: &actix_web::HttpRequest| {
                Box::pin(provider(req.clone()))
                    as futures::future::LocalBoxFuture<'static, error::AppResult<serde_json::Value>>
            });
        self.0.entry(template).or_default().push(boxed);
    }

    /// Appends `other`'s providers after this one's.
    pub(crate) fn append(&mut self, other: PageContexts) {
        for (template, providers) in other.0 {
            self.0.entry(template).or_default().extend(providers);
        }
    }

    /// The providers registered for `template`, in registration order.
    #[must_use]
    pub fn for_template(&self, template: &str) -> &[std::sync::Arc<PageContextFn>] {
        self.0.get(template).map_or(&[], Vec::as_slice)
    }
}

#[derive(Copy, Clone, PartialEq, serde::Serialize)]
pub enum Env {
    Dev,
    Prod,
}

pub struct AppData {
    pub tera: Tera,
    pub db: SqlitePool,
    /// Convenience mirrors of the matching [`config::Config`] fields, which is
    /// the source of truth. Kept because handlers read them constantly and
    /// they are immutable for the process's lifetime.
    pub env: Env,
    pub domain: String,
    pub protocol: String,
    pub smtp_from: String,
    pub email_verification_enabled: bool,
    pub context_injector: Option<std::sync::Arc<ContextInjectorFn>>,
    /// Every language the app serves, already resolved: framework base
    /// translations < app files, and each non-default language deep-merged
    /// over the default (see [`i18n::build_locales`]/[`i18n::resolve_locales`]).
    pub locales: std::collections::HashMap<String, serde_json::Value>,
    /// How a request's language is decided (see [`FrameworkApp::locales`]).
    pub locale_selector: i18n::LocaleSelector,
    /// The active theme and its ancestors (see [`mod@themes`]). `tera` holds the
    /// stack's templates; this is kept for static assets and dev servers.
    pub themes: std::sync::Arc<themes::ThemeStack>,
    /// The whole validated configuration, including the secrets (which are
    /// [`secrecy::SecretString`] and so cannot be logged by accident).
    pub config: std::sync::Arc<config::Config>,
}

impl AppData {
    /// The JWT signing key.
    ///
    /// A method rather than a field so every read of the secret is a visible
    /// call rather than a field access that could be swept into a `Debug`
    /// print or a serialised context.
    #[must_use]
    pub fn jwt_secret(&self) -> &str {
        self.config.jwt_secret()
    }
}

impl AppData {
    /// Everything the framework puts into every page's context before the
    /// app's own injector runs: `t`/`lang`/`lang_prefix` and an
    /// (empty unless [`FrameworkApp::models`] fills it) `nav` list, so theme
    /// layouts can always loop over it.
    pub fn inject_request_context(
        &self,
        req: &actix_web::HttpRequest,
        value: &mut serde_json::Value,
    ) {
        self.inject_request_locale(req, value);
        if let Some(obj) = value.as_object_mut() {
            obj.entry("nav").or_insert_with(|| serde_json::json!([]));
            obj.entry("nav_groups")
                .or_insert_with(|| serde_json::json!([]));
            // Only while it is on, so the key costs a page nothing otherwise.
            if req.extensions().get::<maintenance::Active>().is_some() {
                obj.insert("maintenance_mode".to_string(), serde_json::json!(true));
            }
        }
    }

    /// The language resolved for this request (set by the framework's locale
    /// middleware), falling back to the selector's default.
    #[must_use]
    pub fn request_lang(&self, req: &actix_web::HttpRequest) -> String {
        req.extensions().get::<i18n::RequestLang>().map_or_else(
            || self.locale_selector.default_lang().to_string(),
            |l| l.0.clone(),
        )
    }

    /// The URL prefix links must carry to stay in the request's language:
    /// `"/de"` in `Path` mode on a non-default language, otherwise `""`.
    #[must_use]
    pub fn lang_prefix(&self, req: &actix_web::HttpRequest) -> String {
        if let i18n::LocaleSelector::Path { default } = &self.locale_selector {
            let lang = self.request_lang(req);
            if lang != *default {
                return format!("/{lang}");
            }
        }
        String::new()
    }

    /// One language's full translation tree (already fallback-resolved).
    /// Unknown languages get the default language's tree.
    #[must_use]
    pub fn locale(&self, lang: &str) -> serde_json::Value {
        self.locales
            .get(lang)
            .or_else(|| self.locales.get(self.locale_selector.default_lang()))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}))
    }

    /// Inserts `t`, `lang` and `lang_prefix` for the request's resolved
    /// language — runs automatically before every `render_tpl`.
    ///
    /// `t` is **one** language's tree, not all of them. Every page's render
    /// context is also serialised into the page for client-side code (see
    /// `inject_page_props`), and this used to insert an `i18n` key holding
    /// *every* configured language's full translations: 16 KB per page in the
    /// starter, 40 KB in a real app, referenced by no template and no client
    /// script. Apps that genuinely need another language on the client should
    /// fetch it, not ship it on every page.
    pub fn inject_request_locale(
        &self,
        req: &actix_web::HttpRequest,
        value: &mut serde_json::Value,
    ) {
        let Some(obj) = value.as_object_mut() else {
            return;
        };
        let lang = self.request_lang(req);
        obj.insert("t".to_string(), self.locale(&lang));
        obj.insert(
            "lang_prefix".to_string(),
            serde_json::json!(self.lang_prefix(req)),
        );
        obj.insert("lang".to_string(), serde_json::json!(lang));
    }
}

pub trait RenderTplExt {
    fn render_tpl<'a, T: serde::Serialize>(
        &'a self,
        template: &'a str,
        context: &T,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HttpResponse> + 'a>>;
}

impl RenderTplExt for actix_web::HttpRequest {
    fn render_tpl<'a, T: serde::Serialize>(
        &'a self,
        template: &'a str,
        context: &T,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HttpResponse> + 'a>> {
        let app_data = self
            .app_data::<actix_web::web::Data<crate::AppData>>()
            .unwrap()
            .clone();
        let explicit = serde_json::to_value(context).unwrap_or_else(|_| serde_json::json!({}));
        let providers: Vec<std::sync::Arc<PageContextFn>> = self
            .app_data::<actix_web::web::Data<PageContexts>>()
            .map(|p| p.for_template(template).to_vec())
            .unwrap_or_default();

        Box::pin(async move {
            // Page-context providers lay the base, the handler's own context
            // goes on top: a handler re-rendering a form with submitted
            // values or an error message always wins.
            let mut value = if providers.is_empty() {
                explicit
            } else {
                let mut base = serde_json::Map::new();
                for provider in &providers {
                    match provider(self).await {
                        Ok(serde_json::Value::Object(map)) => base.extend(map),
                        Ok(_) => {}
                        Err(err) => return actix_web::ResponseError::error_response(&err),
                    }
                }
                if let serde_json::Value::Object(map) = explicit {
                    base.extend(map);
                }
                serde_json::Value::Object(base)
            };

            // The injectors are synchronous: load the user's grants (once per
            // request) first, so the sidebar shows the sections they grant.
            grants::preload(self).await;

            // Locale context first, app injector second — an app that wants
            // to override `t`/`lang` for a request simply wins.
            app_data.inject_request_context(self, &mut value);
            if let Some(injector) = &app_data.context_injector {
                injector(self, &mut value);
            }

            app_data.render_template(template, &value).await
        })
    }
}

impl AppData {
    pub async fn render(&self, template: &str) -> HttpResponse {
        self.render_template(template, &serde_json::json!({})).await
    }

    pub async fn render_tpl<T: serde::Serialize>(
        &self,
        template: &str,
        context: &T,
    ) -> HttpResponse {
        self.render_template(template, context).await
    }

    pub async fn render_template<T: serde::Serialize>(
        &self,
        template_name: &str,
        context_data: &T,
    ) -> HttpResponse {
        let value = match serde_json::to_value(context_data) {
            Ok(value) => value,
            Err(err) => {
                error!("Context serialization error: {err}");
                return HttpResponse::InternalServerError().body("Context serialization error");
            }
        };
        let context = match Context::from_serialize(&value) {
            Ok(ctx) => ctx,
            Err(err) => {
                error!("Context serialization error: {err}");
                return HttpResponse::InternalServerError().finish();
            }
        };

        // In dev, a theme's dev server (child first) serves the freshest
        // version of the page; the built templates are the fallback.
        let rendered = match self.dev_template(template_name).await {
            Some(tera) => tera.render(template_name, &context),
            // Names are used verbatim: template names can legitimately
            // contain underscores (e.g. a `sort_items` table's pages).
            None => self.tera.render(template_name, &context),
        };
        match rendered {
            Ok(html) => HttpResponse::Ok()
                .content_type("text/html")
                .body(inject_page_props(html, &value)),
            Err(err) => {
                error!("Template rendering error ({template_name}): {err}");
                HttpResponse::InternalServerError().finish()
            }
        }
    }

    /// `ENV=dev` only: the page fetched from the first theme dev server that
    /// serves it, parsed into a copy of the built templates (so it can still
    /// extend/include them). `None` in prod, or when no dev server has it.
    async fn dev_template(&self, template_name: &str) -> Option<Tera> {
        if self.env != Env::Dev {
            return None;
        }
        let path = if template_name == "index" {
            ""
        } else {
            template_name
        };
        for server in self.themes.dev_servers() {
            let url = format!("{server}/{path}");
            let html = match reqwest::get(&url).await {
                Ok(res) if res.status().is_success() => match res.text().await {
                    Ok(html) => html,
                    Err(err) => {
                        error!("Failed to read {url}: {err}");
                        continue;
                    }
                },
                Ok(res) => {
                    debug!("Theme dev server {url} returned {}", res.status());
                    continue;
                }
                Err(err) => {
                    debug!("Theme dev server {server} unreachable: {err}");
                    continue;
                }
            };
            let mut tera = self.tera.clone();
            // Marked like the built templates, so the dev page's scripts are
            // the same ones the production page would give a nonce.
            if let Err(err) = tera.add_raw_template(template_name, &stamp_template_scripts(&html)) {
                error!("Dev template {template_name} from {server} is invalid: {err}");
                return None;
            }
            return Some(tera);
        }
        None
    }

    /// Renders an email template to an HTML string (via the Astro dev server
    /// in dev, from the embedded templates in prod).
    ///
    /// # Errors
    ///
    /// Returns a [`RenderError`] — a real error type rather than a `String`, so
    /// a caller can attach context with
    /// [`ErrorContext::context`](crate::error::ErrorContext::context) and keep
    /// Tera's own explanation reachable through `source()`.
    pub async fn render_email<T: serde::Serialize>(
        &self,
        template_name: &str,
        context_data: &T,
    ) -> Result<String, RenderError> {
        let context = Context::from_serialize(context_data).map_err(RenderError::Context)?;
        let rendered = match self.dev_template(template_name).await {
            Some(tera) => tera.render(template_name, &context),
            None => self.tera.render(template_name, &context),
        };
        // No request, so no nonce to fill in — and the script placeholder of
        // the theme's templates must not leave the server in a mail or PDF.
        rendered
            .map(strip_template_nonces)
            .map_err(|source| RenderError::Template {
                template: template_name.to_string(),
                source,
            })
    }
}

/// Why a template could not be turned into HTML.
///
/// Tera's own message stays reachable as `source()`, so
/// [`crate::observability::source_chain`] renders the whole explanation —
/// which for a template error is the part that names the line and the missing
/// variable.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("serializing the template context")]
    Context(#[source] tera::Error),
    #[error("rendering template `{template}`")]
    Template {
        template: String,
        #[source]
        source: tera::Error,
    },
}

/// Placeholder emitted by the frontend layout. When present, it is filled
/// with the page's render context as JSON so client-side code (islands,
/// inline scripts) can read the same data the page was rendered with —
/// without a second request. Pages whose layout omits the tag get nothing
/// injected.
const PAGE_PROPS_TAG: &str = r#"<script type="application/json" id="__fse-props__"></script>"#;

fn inject_page_props(html: String, context: &serde_json::Value) -> String {
    if !html.contains(PAGE_PROPS_TAG) {
        return html;
    }
    let Ok(json) = serde_json::to_string(context) else {
        return html;
    };
    // Escape `<` so context data containing "</script>" (or "<!--") cannot
    // break out of the script element; `<` is valid JSON and decodes
    // back to `<` in `JSON.parse`.
    let json = json.replace('<', "\\u003c");
    let filled = format!(r#"<script type="application/json" id="__fse-props__">{json}</script>"#);
    html.replacen(PAGE_PROPS_TAG, &filled, 1)
}

type ConfigureFn = Box<dyn Fn(&mut web::ServiceConfig) + Send + Sync + 'static>;
type CronjobsFn = Box<
    dyn FnOnce(
        JobScheduler,
        SqlitePool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>>,
    >,
>;
type StartupFn = Box<
    dyn FnOnce(
        SqlitePool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>>,
    >,
>;

/// The generated-CRUD mounter installed by [`FrameworkApp::models`] —
/// shared (`Arc`) because every worker's `App` applies it.
type ModelRoutesFn = std::sync::Arc<dyn Fn(&mut web::ServiceConfig) + Send + Sync>;

pub struct FrameworkApp {
    themes: Vec<themes::Theme>,
    active_theme: Option<String>,
    nav_injector: Option<std::sync::Arc<ContextInjectorFn>>,
    configure_fn: Option<ConfigureFn>,
    model_routes: Option<ModelRoutesFn>,
    cronjobs_fn: Option<CronjobsFn>,
    startup_fn: Option<StartupFn>,
    context_injector: Option<std::sync::Arc<ContextInjectorFn>>,
    migrator: Option<sqlx::migrate::Migrator>,
    rate_limit_exempt_prefixes: Vec<String>,
    locales_dir: Option<&'static Dir<'static>>,
    locale_selector: i18n::LocaleSelector,
    modules: Vec<modules::ModuleDef>,
    service_name: Option<String>,
    service_version: Option<String>,
    api_docs: Option<std::sync::Arc<models::openapi::ApiDocs>>,
    cors: Option<config::CorsConfig>,
    page_contexts: PageContexts,
    user_reader: Option<auth::ReadUserFn>,
    /// Whether any non-admin role has a permission (from the role type of
    /// [`FrameworkApp::models`]), for the boot check of module permissions.
    role_grants: Option<fn(&str) -> bool>,
    commands: Vec<modules::Command>,
    tenancy: Option<tenancy::Tenancy>,
    grants_loader: grants::GrantsLoader,
    /// The app's hand-written permissions, for the grants catalog.
    permissions: Vec<&'static str>,
    /// [`FrameworkApp::audit_log`], and the audit log it resolves to at boot.
    audit: Option<audit::AuditLog>,
    audit_runtime: Option<std::sync::Arc<audit::Audit>>,
    /// `as_str()` of every admin role (from [`FrameworkApp::models`]).
    admin_roles: Option<fn() -> Vec<&'static str>>,
}

impl Default for FrameworkApp {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameworkApp {
    #[must_use]
    pub fn new() -> Self {
        Self {
            themes: Vec::new(),
            active_theme: None,
            nav_injector: None,
            configure_fn: None,
            model_routes: None,
            cronjobs_fn: None,
            startup_fn: None,
            context_injector: None,
            migrator: None,
            rate_limit_exempt_prefixes: Vec::new(),
            locales_dir: None,
            locale_selector: i18n::LocaleSelector::default(),
            modules: Vec::new(),
            service_name: None,
            service_version: None,
            api_docs: None,
            cors: None,
            page_contexts: PageContexts::default(),
            user_reader: None,
            role_grants: None,
            commands: Vec::new(),
            tenancy: None,
            grants_loader: grants::GrantsLoader::default(),
            permissions: Vec::new(),
            audit: None,
            audit_runtime: None,
            admin_roles: None,
        }
    }

    /// Publishes the app's API documentation: `GET /api/openapi.json` (the
    /// `OpenAPI` 3.0 document) and `GET /api/docs` (a browsable page for it).
    ///
    /// The document is generated from every `#[model(api)]` struct, so it
    /// cannot drift from the endpoints those models actually expose. Routes
    /// written by hand are described by passing their paths — merged over the
    /// generated ones, so a hand-written entry replaces a generated path of
    /// the same name.
    ///
    /// ```ignore
    /// .api_docs(ApiDocs::new("Example API", env!("CARGO_PKG_VERSION"), "Public data.")
    ///     .paths(json!({
    ///         "/api/events": { "get": { "summary": "List events", "responses": { ... } } }
    ///     })))
    /// ```
    ///
    /// Both routes mount after [`FrameworkApp::configure`], so an app can
    /// replace either by claiming the same path itself.
    #[must_use]
    pub fn api_docs(mut self, docs: models::openapi::ApiDocs) -> Self {
        self.api_docs = Some(std::sync::Arc::new(docs));
        self
    }

    /// The default cross-origin policy, used when `CORS_ALLOWED_ORIGINS` is
    /// unset. The environment variable wins, so an operator can widen or
    /// narrow access without a code change.
    ///
    /// Omit this and cross-origin requests are refused, which is what an app
    /// without a public API wants.
    ///
    /// ```ignore
    /// // a public, unauthenticated read API:
    /// .cors(CorsConfig::Any)
    /// // a named front end that may send the session cookie:
    /// .cors(CorsConfig::Origins(vec!["https://app.example.com".into()]))
    /// ```
    ///
    /// **This applies to the whole app, not just `/api`.** With
    /// [`config::CorsConfig::Any`] every page becomes readable cross-origin —
    /// anonymously, since that mode never permits credentials, so a caller
    /// learns no more than its own server could by fetching the URL. It is
    /// still a wider grant than most apps need: to allow one subtree only,
    /// leave this unset and wrap [`cors_middleware`] around that
    /// [`web::scope`] instead.
    #[must_use]
    pub fn cors(mut self, cors: config::CorsConfig) -> Self {
        self.cors = Some(cors);
        self
    }

    /// The name this app reports as `service.name` on every span and log
    /// record — what a telemetry backend groups by, and what tells two
    /// services apart in one trace.
    ///
    /// Defaults to the `SERVICE_NAME` environment variable, then to the
    /// executable's file name. Pass `env!("CARGO_PKG_NAME")` to pin it to the
    /// crate name instead:
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .service_name(env!("CARGO_PKG_NAME"))
    ///     .service_version(env!("CARGO_PKG_VERSION"))
    /// ```
    #[must_use]
    pub fn service_name(mut self, name: impl Into<String>) -> Self {
        self.service_name = Some(name.into());
        self
    }

    /// The release this app reports as `service.version` — the thing that lets
    /// an error backend say "started in v1.4.2" and a dashboard compare error
    /// rates across deploys.
    ///
    /// Defaults to the `SERVICE_VERSION` environment variable, then to
    /// `"unknown"`. In CI, prefer the commit SHA over the crate version, since
    /// two builds of the same version are not the same binary.
    #[must_use]
    pub fn service_version(mut self, version: impl Into<String>) -> Self {
        self.service_version = Some(version.into());
        self
    }

    /// Installs a theme (see [`mod@themes`]). Install a parent and its child and
    /// the child becomes active; the parent fills in every template and
    /// asset the child doesn't have. Several unrelated themes can be
    /// installed side by side — pick one with [`FrameworkApp::active_theme`]
    /// or the `THEME` environment variable.
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .theme(Theme::embedded(&fse_theme_default::DIST))
    ///     .theme(Theme::from_directory("my-theme")?)
    /// ```
    #[must_use]
    pub fn theme(mut self, theme: themes::Theme) -> Self {
        self.themes.push(theme);
        self
    }

    /// Installs every theme of `set` and, when the set names one, activates
    /// it — the usual way in, with the app's `themes/` folder and `fse.toml`
    /// behind [`themes!`]:
    ///
    /// ```ignore
    /// FrameworkApp::new().themes(
    ///     full_stack_engine::themes!()
    ///         .with(Theme::embedded(&fse_theme_default::DIST)),
    /// )
    /// ```
    #[must_use]
    pub fn themes(mut self, set: themes::ThemeSet) -> Self {
        let (installed, active) = set.into_parts();
        self.themes.extend(installed);
        if active.is_some() {
            self.active_theme = active;
        }
        self
    }

    /// Activates an installed theme by its `theme.json` name. The `THEME`
    /// environment variable, when set, takes precedence.
    #[must_use]
    pub fn active_theme(mut self, name: impl Into<String>) -> Self {
        self.active_theme = Some(name.into());
        self
    }

    /// Adds a reusable module (see [`modules::ModuleDef`]): its routes mount
    /// between the app's and the generated CRUD, its locales layer between
    /// the framework's and the app's, its cronjobs start with the app's, and
    /// its `#[model]` structs register simply because the crate is linked.
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .module(fse_module_erp::module())
    /// ```
    #[must_use]
    pub fn module(mut self, def: modules::ModuleDef) -> Self {
        // Added twice (by hand and through `modules!()`) is mounted once.
        if !self.modules.iter().any(|m| m.name == def.name) {
            self.modules.push(def);
        }
        self
    }

    /// Adds every module of `defs` in order — the app's enabled modules from
    /// `fse.toml`, via [`modules!`]:
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .module(full_stack_engine::auth_module::module::<AppRole>())
    ///     .modules(full_stack_engine::modules!())
    /// ```
    #[must_use]
    pub fn modules(self, defs: impl IntoIterator<Item = modules::ModuleDef>) -> Self {
        defs.into_iter().fold(self, Self::module)
    }

    /// The app's locale files and the one language-switching strategy in
    /// effect. Every rendered template automatically receives `t` (the
    /// request's language, framework base translations < app files, missing
    /// keys falling back to the default language), `lang`, `lang_prefix`
    /// and `i18n`.
    ///
    /// ```ignore
    /// static LOCALES: Dir = include_dir!("$CARGO_MANIFEST_DIR/locales");
    ///
    /// // one fixed language:
    /// .locales(&LOCALES, LocaleSelector::Hardcoded("en".into()))
    /// // by domain:
    /// .locales(&LOCALES, LocaleSelector::Domain {
    ///     map: vec![("example.de".into(), "de".into())],
    ///     default: "en".into(),
    /// })
    /// // by path prefix (default language unprefixed, /de/... for German):
    /// .locales(&LOCALES, LocaleSelector::Path { default: "en".into() })
    /// ```
    #[must_use]
    pub fn locales(mut self, dir: &'static Dir<'static>, selector: i18n::LocaleSelector) -> Self {
        self.locales_dir = Some(dir);
        self.locale_selector = selector;
        self
    }

    /// Mounts generated CRUD routes for every `#[model]` struct linked into
    /// the binary (including ones from module crates). `R` is the app's role
    /// enum from `define_roles!` — generated endpoints check the model's
    /// conventional `<base>.read`/`<base>.write` permissions against it.
    ///
    /// Generated routes register *after* [`FrameworkApp::configure`] routes,
    /// so a same-path route in the app simply overrides the generated one.
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .configure(services::configure)
    ///     .models::<AppRole>()
    ///     .run().await
    /// ```
    #[must_use]
    pub fn models<R: structs::Role>(mut self) -> Self {
        self.model_routes = Some(std::sync::Arc::new(models::mount_all::<R>));
        self.nav_injector = Some(std::sync::Arc::new(Box::new(models::inject_nav::<R>)));
        self.user_reader = Some(auth::read_current_user::<R>);
        self.role_grants = Some(|permission| {
            R::all()
                .iter()
                .any(|role| !role.is_admin() && role.has_permission(permission))
        });
        self.admin_roles = Some(tenancy::admin_roles::<R>);
        self
    }

    /// Turns on the audit log: every generated change (old → new), every
    /// sign-in, refused or failed attempt and access change, and what the
    /// system does, in a tamper-evident chain per database — read on
    /// `/admin/audit` with `audit_log.read`, a record's own history on its
    /// page. Needs `AUDIT_SIGNING_KEY` outside dev. See [`audit`].
    ///
    /// ```ignore
    /// FrameworkApp::new().models::<AppRole>().audit_log(AuditLog::default())
    /// ```
    #[must_use]
    pub fn audit_log(mut self, log: audit::AuditLog) -> Self {
        self.audit = Some(log);
        self
    }

    /// The audit log this app runs with, resolved once (key from the
    /// builder or the environment; a made-up one in dev and tests).
    pub(crate) fn resolve_audit(
        &mut self,
        lenient: bool,
    ) -> Result<Option<std::sync::Arc<audit::Audit>>, String> {
        if self.audit_runtime.is_none()
            && let Some(log) = self.audit.clone()
        {
            self.audit_runtime = Some(std::sync::Arc::new(audit::Audit::resolve(log, lenient)?));
        }
        Ok(self.audit_runtime.clone())
    }

    /// Permissions from data: `load` returns what the signed-in user's rows
    /// (role assignments, memberships, …) grant, each with where it applies.
    /// It runs at most once per request, with the request's database, for
    /// users whose role is neither an admin nor the no-access role — on top
    /// of the role's own permissions. See [`grants`] for the model options
    /// that decide which rows a grant reaches.
    ///
    /// ```ignore
    /// .models::<AppRole>()
    /// .grants(|db, user| async move { access::grants_of(&db, user.id()).await })
    /// ```
    #[must_use]
    pub fn grants<F, Fut>(mut self, load: F) -> Self
    where
        F: Fn(models::Db, models::CurrentUser) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = error::AppResult<grants::Grants>> + Send + 'static,
    {
        self.grants_loader = grants::GrantsLoader::new(load);
        self
    }

    /// Permissions the app's hand-written routes check (`reports.export`),
    /// so a role editor offers them next to the models' — see
    /// [`grants::Catalog`]. Modules declare theirs with
    /// [`modules::ModuleDef::permissions`].
    #[must_use]
    pub fn permissions<I>(mut self, permissions: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.permissions.extend(permissions);
        self
    }

    /// Makes the app multi-tenant: every tenant gets its own `SQLite`
    /// database on its own subdomain (`<slug>.DOMAIN`), and a portal on
    /// `DOMAIN` holds the accounts — registration, login, the list of the
    /// account's tenants, signing up a new tenant, invitations. One login
    /// reaches every tenant the account belongs to. See [`tenancy`] and
    /// `docs/tenancy.md`.
    ///
    /// ```ignore
    /// FrameworkApp::new()
    ///     .tenancy(Tenancy::subdomain::<AppRole>())   // brings the auth flows
    ///     .models::<AppRole>()
    ///     .migrator(sqlx::migrate!())
    /// ```
    ///
    /// Handlers then use `req.db()` ([`tenancy::RequestDb`]) instead of
    /// `data.db`, which is a closed, empty database in such an app.
    #[must_use]
    pub fn tenancy(mut self, tenancy: tenancy::Tenancy) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    /// The shared tenancy state for the stack — `None` without tenancy.
    fn tenancy_state(
        &self,
        runtime: Option<tenancy::TenancyRuntime>,
        cfg: &config::Config,
    ) -> Result<Option<web::Data<tenancy::TenancyState>>, String> {
        match (self.tenancy.as_ref(), runtime) {
            (None, None) => Ok(None),
            (Some(def), Some(runtime)) => {
                self.tenancy_problems()?;
                Ok(Some(web::Data::new(tenancy::TenancyState::new(
                    def.def, runtime, cfg,
                ))))
            }
            _ => Err("tenancy was configured but not booted".to_string()),
        }
    }

    /// What tenancy can't be combined with yet, every problem at once.
    fn tenancy_problems(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        if self.modules.iter().any(|m| m.name == "auth") {
            problems.push(
                "tenancy brings the auth flows itself: remove \
                 `.module(auth_module::module::<AppRole>())`",
            );
        }
        if self.model_routes.is_none() {
            problems.push("tenancy needs the app's roles: call `.models::<AppRole>()`");
        }
        if self.startup_fn.is_some() || self.modules.iter().any(|m| m.on_startup.is_some()) {
            problems.push(
                "on_startup hooks don't run with tenancy yet: every tenant has its own \
                 database, and there is no per-tenant hook",
            );
        }
        let settings_context = !self.page_contexts.for_template("settings").is_empty()
            || self
                .modules
                .iter()
                .any(|m| !m.page_contexts.for_template("settings").is_empty());
        if settings_context {
            problems.push(
                "page_context(\"settings\") can't be used with tenancy: /settings is the \
                 portal's account page",
            );
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(format!("Tenancy setup:\n  - {}", problems.join("\n  - ")))
        }
    }

    /// Opens the platform database, creates the platform operator from
    /// `ADMIN_EMAIL`, and opens and migrates every tenant's database.
    async fn boot_tenancy(&mut self, cfg: &config::Config) -> tenancy::TenancyRuntime {
        let fail = |err: String| -> ! {
            error!("{err}");
            panic!("{err}");
        };
        if let Err(problems) = self.tenancy_problems() {
            fail(problems);
        }
        let tenancy_cfg = tenancy::TenancyConfig::from_env(cfg)
            .unwrap_or_else(|err| fail(format!("Tenancy configuration:\n{err}")));
        let platform = tenancy::platform::open(&tenancy_cfg.platform_database_url)
            .await
            .unwrap_or_else(|err| fail(err));
        let audit = self.audit_runtime.is_some();
        if audit {
            audit::ensure_schema(&platform).await.unwrap_or_else(|err| {
                fail(format!(
                    "creating the audit log in the platform database: {err}"
                ))
            });
        }
        auth_module::bootstrap_admin::<structs::DefaultRole>(platform.clone())
            .await
            .unwrap_or_else(|err| fail(format!("Creating the platform operator failed: {err}")));
        let migrator = match self.migrator.take() {
            Some(migrator) => migrator,
            None => sqlx::migrate::Migrator::new(std::path::Path::new(&cfg.migrations_dir))
                .await
                .unwrap_or_else(|err| fail(format!("Failed to load migrations: {err}"))),
        };
        let on_provision = self.tenancy.as_ref().and_then(|t| t.on_provision.clone());
        let registry = std::sync::Arc::new(
            tenancy::registry::TenantRegistry::new(
                platform,
                tenancy::registry::Storage::Dir(tenancy_cfg.tenants_dir.clone()),
                Some(tenancy::registry::Schema::Migrator(std::sync::Arc::new(
                    migrator,
                ))),
                &cfg.protocol,
                &cfg.domain,
            )
            .with_on_provision(on_provision)
            .with_audit(audit),
        );
        registry
            .migrate_all()
            .await
            .unwrap_or_else(|err| fail(format!("Reading the tenants failed: {err}")));
        tenancy::registry::install_global(registry.clone());
        tenancy::TenancyRuntime {
            registry,
            signups_per_day: tenancy_cfg.signups_per_day,
        }
    }

    /// A command, run as `./app <name> [args...]` (`cargo run -- <name>`)
    /// instead of serving — see [`modules::Command`]. Shadows a module's
    /// command of the same name.
    ///
    /// ```ignore
    /// .command("cleanup", "Delete expired drafts", |ctx| Box::pin(cleanup(ctx)))
    /// ```
    #[must_use]
    pub fn command(
        mut self,
        name: &'static str,
        about: &'static str,
        run: modules::CommandFn,
    ) -> Self {
        self.commands.push(modules::Command { name, about, run });
        self
    }

    /// Every command: the app's, then each module's, then the framework's
    /// own (`maintenance`). An app command shadows a module's or the
    /// framework's of the same name; the first module wins between modules.
    pub(crate) fn all_commands(&self) -> Vec<modules::Command> {
        const BUILT_IN: [modules::Command; 4] = [
            modules::Command {
                name: "maintenance",
                about: "Turn maintenance mode on or off: maintenance on|off|status",
                run: maintenance::command,
            },
            modules::Command {
                name: "audit-verify",
                about: "Check the audit log: audit-verify [chain ...] | audit-verify --file export.jsonl",
                run: audit::commands::verify,
            },
            modules::Command {
                name: "audit-checkpoint",
                about: "Sign the audit log's newest entries now: audit-checkpoint [chain ...]",
                run: audit::commands::checkpoint,
            },
            modules::Command {
                name: "audit-keygen",
                about: "Print a new AUDIT_SIGNING_KEY",
                run: audit::commands::keygen,
            },
        ];
        let mut all: Vec<modules::Command> = Vec::new();
        for command in self
            .commands
            .iter()
            .chain(self.modules.iter().flat_map(|m| &m.commands))
            .chain(BUILT_IN.iter())
        {
            if !all.iter().any(|c| c.name == command.name) {
                all.push(*command);
            }
        }
        all
    }

    /// Path prefixes exempt from the site-wide rate limiter (see
    /// [`rate_limiter::global_rate_limiter`]). Use for routes that are hit
    /// legitimately from a single IP at high volume — e.g. a public `/api`
    /// consumed server-side by an SSR site, which would otherwise be throttled
    /// as one client. An exempt prefix has **no** per-IP limit, so keep the list
    /// tight.
    ///
    /// ```ignore
    /// FrameworkApp::new().rate_limit_exempt_prefixes(["/api"]).run().await
    /// ```
    #[must_use]
    pub fn rate_limit_exempt_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rate_limit_exempt_prefixes = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Supplies migrations embedded in the binary at compile time, so a built
    /// app carries its schema with it and needs no `migrations/` directory next
    /// to the executable. Pass `sqlx::migrate!()` (which reads
    /// `$CARGO_MANIFEST_DIR/migrations`) from your app:
    ///
    /// ```ignore
    /// FrameworkApp::new().migrator(sqlx::migrate!()).run().await
    /// ```
    ///
    /// When omitted, migrations are loaded at runtime from the `MIGRATIONS_DIR`
    /// environment variable (default `./migrations`).
    #[must_use]
    pub fn migrator(mut self, migrator: sqlx::migrate::Migrator) -> Self {
        self.migrator = Some(migrator);
        self
    }

    /// Adds context to every render of the template `template` — including
    /// pages a module renders, which an app cannot otherwise put data into.
    /// The provider runs (async, with the request) before each render of
    /// that template; its object is merged *under* the handler's own
    /// context, so a handler's keys (an error, re-submitted values) win.
    /// Several providers for one template merge in registration order.
    ///
    /// ```ignore
    /// // The auth module's /settings page, plus the app's runner profile:
    /// .page_context("settings", services::runner::settings_context)
    ///
    /// async fn settings_context(req: HttpRequest) -> AppResult<Value> {
    ///     let Ok(claims) = read_jwt::<AppRole>(&req) else { return Ok(json!({})) };
    ///     // ... load what the page needs for `claims.sub`
    /// }
    /// ```
    ///
    /// An `Err` renders that error's page instead of the template.
    #[must_use]
    pub fn page_context<F, Fut>(mut self, template: &'static str, provider: F) -> Self
    where
        F: Fn(actix_web::HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = error::AppResult<serde_json::Value>> + 'static,
    {
        self.page_contexts.add(template, provider);
        self
    }

    #[must_use]
    pub fn global_context_injector<F>(mut self, f: F) -> Self
    where
        F: Fn(&actix_web::HttpRequest, &mut serde_json::Value) + Send + Sync + 'static,
    {
        self.context_injector = Some(std::sync::Arc::new(Box::new(f)));
        self
    }

    #[must_use]
    pub fn configure<F>(mut self, f: F) -> Self
    where
        F: Fn(&mut web::ServiceConfig) + Send + Sync + 'static,
    {
        self.configure_fn = Some(Box::new(f));
        self
    }

    #[must_use]
    pub fn cronjobs<F, Fut>(mut self, f: F) -> Self
    where
        F: FnOnce(JobScheduler, SqlitePool) -> Fut + 'static,
        Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>> + 'static,
    {
        self.cronjobs_fn = Some(Box::new(move |sched, pool| Box::pin(f(sched, pool))));
        self
    }

    /// Runs once at boot, after migrations have applied and before the HTTP
    /// server starts accepting connections — for one-time setup that needs
    /// the real database (e.g. seeding a first admin account from an env
    /// var if none exists yet). Given the same pool the app serves requests
    /// with, not a separate connection like [`FrameworkApp::cronjobs`].
    ///
    /// ```ignore
    /// FrameworkApp::new().on_startup(bootstrap_admin).run().await
    /// ```
    #[must_use]
    pub fn on_startup<F, Fut>(mut self, f: F) -> Self
    where
        F: FnOnce(SqlitePool) -> Fut + 'static,
        Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>> + 'static,
    {
        self.startup_fn = Some(Box::new(move |pool| Box::pin(f(pool))));
        self
    }

    /// Boots the application: connects the database, runs migrations, starts
    /// the cron scheduler and serves HTTP until the process is stopped.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::Error`] if the database file can't be created or the
    /// server can't bind its port.
    ///
    /// # Panics
    ///
    /// Panics at startup if required configuration (`DOMAIN`, `PROTOCOL`,
    /// `JWT_SECRET`, `DATABASE_URL`) is missing, or if the database, its
    /// migrations, the [`FrameworkApp::on_startup`] hook, or the cron
    /// scheduler fail to initialize — failing loudly at boot instead of
    /// running half-configured.
    // The boot sequence reads top-to-bottom on purpose; splitting it into
    // helpers would only scatter the order things happen in.
    #[allow(clippy::too_many_lines)]
    pub async fn run(mut self) -> std::io::Result<()> {
        // The `.env` file is read *before* observability is configured, or
        // `RUST_LOG`/`LOG_FORMAT`/`SENTRY_DSN` set there would be invisible —
        // the logger used to be initialised first, which silently ignored
        // every logging setting an app kept in its `.env`.
        let env_file = load_env_file();

        // `--healthcheck` turns the binary into its own probe and exits. This
        // exists so a container image needs no `curl`: the runtime layer is
        // `debian-slim` plus ca-certificates, and adding an HTTP client to it
        // just to answer HEALTHCHECK would be a package (and its CVE stream)
        // carried solely for that.
        if env::args().skip(1).any(|arg| arg == "--healthcheck") {
            return run_healthcheck().await;
        }

        // `--hash-password <password>` prints an Argon2 hash and exits, for
        // seeding an account by hand or fixing one in the database. A flag on
        // the app's own binary rather than a `bin/hash_password.rs` every app
        // copies — and it necessarily uses the same parameters the app
        // verifies with, which a separate tool can drift away from.
        if let Some(password) = flag_value("--hash-password") {
            return run_hash_password(&password);
        }

        // `--routes` prints every generated route (method, path, kind,
        // model, required permission) and exits — the app's surface at a
        // glance, without reading the models. Hand-written routes live in
        // the app's `services/`.
        if env::args().skip(1).any(|arg| arg == "--routes") {
            if let Err(problems) = models::check() {
                eprintln!("{problems}");
            }
            for route in models::route_table() {
                println!("{route}");
            }
            return Ok(());
        }

        // `help` lists the commands; `<command> [args...]` runs one after the
        // usual boot (migrations, startup hooks) instead of serving.
        let args: Vec<String> = env::args().skip(1).collect();
        let commands = self.all_commands();
        if matches!(
            args.first().map(String::as_str),
            Some("help" | "--help" | "-h")
        ) {
            print_commands(&commands);
            return Ok(());
        }
        let command = match args.first().filter(|a| !a.starts_with('-')) {
            None => None,
            Some(name) => {
                let Some(command) = commands.iter().find(|c| c.name == name).copied() else {
                    eprintln!("unknown command `{name}`\n");
                    print_commands(&commands);
                    std::process::exit(2);
                };
                Some(command)
            }
        };

        let env = config::parse_env(env::var("ENV").ok().as_deref());

        // The builder's identity is a *default*: `SERVICE_NAME`/`SERVICE_VERSION`
        // from the environment win, so a release pipeline can stamp the commit
        // SHA without the app editing code.
        let telemetry = observability::Settings::from_env_with_defaults(
            env,
            self.service_name.take(),
            self.service_version.take(),
        );
        // Held until `run` returns, so the exporter's last batch is flushed on
        // shutdown instead of being dropped with the process.
        let _telemetry_guard = observability::init(&telemetry);

        // Reported here rather than where it happened: logging did not exist
        // yet at that point.
        if let Some(path) = env_file {
            debug!(".env file loaded from: {}", path.display());
        } else {
            debug!("No .env file found, relying on system environment variables.");
        }

        info!("Starting application...");

        // One validated read of the whole environment. Every problem is
        // reported together, so a fresh deployment is not fixed by rebooting
        // once per missing variable (see `config`).
        let cfg = std::sync::Arc::new(config::Config::from_env().unwrap_or_else(|err| {
            // `error!` first so the failure reaches the log pipeline (and
            // Sentry) in the same shape as any other, then panic to stop the
            // boot.
            error!("{err}");
            panic!("{err}");
        }));

        // The environment wins over the builder, the same way SERVICE_NAME
        // does: an operator can change who may call the API without a deploy.
        let cfg = match (&cfg.cors, self.cors.take()) {
            (config::CorsConfig::Disabled, Some(from_builder)) => {
                let mut owned = (*cfg).clone();
                owned.cors = from_builder;
                std::sync::Arc::new(owned)
            }
            _ => cfg,
        };

        // The audit log's key, before any database is opened: an app that
        // must log doesn't start without it.
        let audit = self
            .resolve_audit(cfg.env == Env::Dev)
            .unwrap_or_else(|err| {
                error!("{err}");
                panic!("{err}");
            });

        // With tenancy there is no one database: the platform's and the
        // tenants' are opened here, and `AppData::db` is the closed pool, so
        // code that still reaches for it fails instead of touching the wrong
        // data.
        let (db_pool, tenancy) = if self.tenancy.is_some() {
            let runtime = self.boot_tenancy(&cfg).await;
            (closed_pool(), Some(runtime))
        } else {
            let db_pool = init_db(&cfg, self.migrator.take()).await?;
            if audit.is_some() {
                audit::ensure_schema(&db_pool)
                    .await
                    .map_err(|e| std::io::Error::other(format!("creating the audit log: {e}")))?;
            }
            self.run_startup_hooks(&db_pool).await;
            (db_pool, None)
        };
        let cron_pool = tenancy.as_ref().map(|_| db_pool.clone());
        let audit_jobs = audit.clone().map(|audit| {
            let chains = match &tenancy {
                Some(runtime) => audit::jobs::Chains::Tenancy(runtime.registry.platform.clone()),
                None => audit::jobs::Chains::App(db_pool.clone()),
            };
            (audit, chains, cfg.clone(), self.admin_roles)
        });

        if let Some(command) = command {
            let stack = self
                .into_stack(cfg, db_pool, TemplateMode::Lenient, tenancy)
                .unwrap_or_else(|err| panic!("{err}"));
            let ctx = stack.command_ctx(args[1..].to_vec());
            let run = (command.run)(ctx);
            let result = if audit.is_some() {
                audit::scope(audit::system(format!("command:{}", command.name)), run).await
            } else {
                run.await
            };
            return result.map_err(|e| std::io::Error::other(format!("{}: {e}", command.name)));
        }

        let module_crons: Vec<modules::ModuleCronFn> =
            self.modules.iter().filter_map(|m| m.cronjobs).collect();
        let cronjobs_fn = self.cronjobs_fn.take();
        let database_url = cfg.database_url.clone();

        let stack = self
            .into_stack(cfg, db_pool, TemplateMode::Lenient, tenancy)
            .unwrap_or_else(|err| panic!("{err}"));

        // Jobs skip their runs while maintenance mode is on (see
        // `maintenance`), reading the same switch the requests do.
        maintenance::gate_cron_jobs(stack.maintenance.clone());
        start_cron_scheduler(
            cronjobs_fn,
            module_crons,
            &database_url,
            cron_pool,
            audit_jobs,
        )
        .await;
        info!(
            "Theme: {}",
            stack
                .themes
                .chain()
                .iter()
                .map(themes::Theme::name)
                .collect::<Vec<_>>()
                .join(" -> ")
        );

        HttpServer::new(move || stack.app())
            .bind(format!(
                "0.0.0.0:{}",
                env::var("PORT").unwrap_or_else(|_| "8080".to_string())
            ))?
            .run()
            .await
    }

    /// Runs the module and app `on_startup` hooks against `db`.
    pub(crate) async fn run_startup_hooks(&mut self, db: &SqlitePool) {
        // Modules first: the auth module seeds the first admin here, and the
        // app's own hook may well depend on an administrable app.
        for module in &self.modules {
            if let Some(startup) = module.on_startup {
                startup(db.clone())
                    .await
                    .unwrap_or_else(|e| panic!("Module `{}` startup failed: {e}", module.name));
            }
        }
        if let Some(startup_fn) = self.startup_fn.take() {
            startup_fn(db.clone())
                .await
                .expect("Failed to run on_startup hook");
        }
    }

    /// What modules declare and can't do without: their dependencies and a
    /// valid configuration (returned, ready to install); permissions no
    /// role grants are logged.
    fn check_modules(&self) -> Result<Vec<modules::ParsedConfig>, String> {
        for module in &self.modules {
            for dep in &module.depends_on {
                let enabled = self.modules.iter().any(|m| {
                    m.name == *dep || m.app_config.is_some_and(|(package, _)| package == *dep)
                });
                if !enabled {
                    return Err(format!(
                        "module `{}` needs module `{dep}` — enable it with `fse module add {dep}`",
                        module.name
                    ));
                }
            }
        }
        let config_installs: Vec<modules::ParsedConfig> = self
            .modules
            .iter()
            .map(modules::ModuleDef::resolve_config)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        // With a grants loader, data hands permissions out — no role needs
        // to hold them.
        if let Some(grants) = self.role_grants
            && self.grants_loader.0.is_none()
        {
            for module in &self.modules {
                for permission in module.permissions.iter().filter(|p| !grants(p)) {
                    warn!(
                        "module `{}` checks the permission `{permission}`, but no role except \
                     the admin has it — grant it in define_roles!",
                        module.name
                    );
                }
            }
        }
        Ok(config_installs)
    }

    /// The modules as `(package, name)`, for grouping the sidebar.
    fn enabled_modules(&self) -> modules::EnabledModules {
        modules::EnabledModules(std::sync::Arc::new(
            self.modules
                .iter()
                .map(|m| {
                    let package = m.app_config.map_or(m.name, |(package, _)| package);
                    (package.to_string(), m.name.to_string())
                })
                .collect(),
        ))
    }

    /// The app's API document with the modules' hand-written paths merged
    /// in below its own.
    fn merged_api_docs(&self) -> Option<std::sync::Arc<models::openapi::ApiDocs>> {
        self.api_docs.clone().map(|docs| {
            let module_paths: Vec<&serde_json::Value> = self
                .modules
                .iter()
                .filter_map(|m| m.api_paths.as_ref())
                .collect();
            if module_paths.is_empty() {
                return docs;
            }
            let mut paths = serde_json::Map::new();
            for object in module_paths.into_iter().chain([&docs.paths]) {
                if let Some(object) = object.as_object() {
                    paths.extend(object.clone());
                }
            }
            let mut docs = (*docs).clone();
            docs.paths = serde_json::Value::Object(paths);
            std::sync::Arc::new(docs)
        })
    }

    /// Everything a worker's [`App`] is built from — shared by
    /// [`FrameworkApp::run`] and [`testing::TestApp`], so tests run the exact
    /// production stack (middleware order, route order, error pages, CSP).
    // One pass over everything the stack is assembled from, in order —
    // splitting it would scatter what depends on what.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn into_stack(
        mut self,
        cfg: std::sync::Arc<config::Config>,
        db: SqlitePool,
        templates: TemplateMode,
        tenancy: Option<tenancy::TenancyRuntime>,
    ) -> Result<AppStack, String> {
        if self.grants_loader.0.is_some() && self.user_reader.is_none() {
            return Err(
                "FrameworkApp::grants needs the app's role type: call .models::<AppRole>() too"
                    .to_string(),
            );
        }
        let tenancy = self.tenancy_state(tenancy, &cfg)?;
        let active_theme = cfg.theme.clone().or_else(|| self.active_theme.take());
        let theme_stack =
            themes::ThemeStack::resolve(std::mem::take(&mut self.themes), active_theme.as_deref())
                .map_err(|err| format!("Theme setup failed: {err}"))?;
        // A module's pages and theme parts only exist in a theme built after
        // it was enabled.
        if let Some(active) = theme_stack.active() {
            for module in self.modules.iter().filter(|m| m.has_theme) {
                let package = module
                    .app_config
                    .map_or(module.name, |(package, _)| package);
                if !active.manifest().modules.iter().any(|m| m == package) {
                    return Err(format!(
                        "module `{package}` has theme sources (pages, slots), but the active theme \
                         `{}` was built without them — rebuild the app's theme in themes/ \
                         (`bun run build`); an app without its own theme needs one that \
                         extends `{}` to show module pages",
                        active.name(),
                        active.name()
                    ));
                }
            }
        }
        // Template names never carry a `.html` suffix, so Tera's default
        // suffix-based autoescape detection never matches; both loaders enable
        // escaping for every template (raw HTML uses the `safe` filter).
        // Locale-aware `date`/`datetime`/`time`/`number`/`currency`/`slugify`
        // are registered on both, bound to the app's default language.
        let default_lang = self.locale_selector.default_lang().to_string();
        let tera = match templates {
            // Boot: log and skip a broken template, so one bad page doesn't
            // take the whole app down.
            TemplateMode::Lenient => {
                let mut tera = theme_stack.tera();
                filters::register(&mut tera, &default_lang, cfg.currency.clone());
                tera
            }
            // Tests: every broken template is an error.
            TemplateMode::Strict => {
                testing::strict_tera(&theme_stack, &default_lang, cfg.currency.as_deref())?
            }
        };

        let config_installs = self.check_modules()?;

        // Framework-provided context (nav/user) first, then the modules',
        // the app's injector last — the app can override any of them.
        let injectors: Vec<std::sync::Arc<ContextInjectorFn>> = self
            .nav_injector
            .clone()
            .into_iter()
            .chain(
                self.modules
                    .iter()
                    .filter_map(|m| m.context_injector.clone()),
            )
            .chain(self.context_injector.clone())
            .collect();
        let context_injector: Option<std::sync::Arc<ContextInjectorFn>> = match injectors.len() {
            0 | 1 => injectors.into_iter().next(),
            _ => Some(std::sync::Arc::new(Box::new(
                move |req: &actix_web::HttpRequest, value: &mut serde_json::Value| {
                    for injector in &injectors {
                        injector(req, value);
                    }
                },
            ))),
        };

        // Page contexts: modules' first, the app's last, so its keys win.
        let mut page_contexts = PageContexts::default();
        for module in &mut self.modules {
            page_contexts.append(std::mem::take(&mut module.page_contexts));
        }
        page_contexts.append(std::mem::take(&mut self.page_contexts));

        let api_docs = self.merged_api_docs();

        let module_locale_dirs: Vec<&Dir> = self.modules.iter().filter_map(|m| m.locales).collect();
        let locales = i18n::resolve_locales(
            i18n::build_locales_with(
                &module_locale_dirs,
                self.locales_dir,
                tenancy.is_some(),
                self.audit_runtime.is_some(),
            ),
            self.locale_selector.default_lang(),
        );
        let known_langs: Vec<String> = locales.keys().cloned().collect();

        // Built once and shared across all workers (the config holds an Arc to
        // the token buckets), so the site-wide per-IP limit is enforced for the
        // whole process rather than per worker thread. Configured exempt
        // prefixes (e.g. a public `/api`) skip the limiter entirely.
        let enabled_modules = self.enabled_modules();
        let exempt: Vec<String> = self
            .rate_limit_exempt_prefixes
            .iter()
            .chain(
                self.modules
                    .iter()
                    .flat_map(|m| &m.rate_limit_exempt_prefixes),
            )
            .cloned()
            .collect();
        let rate_limit = rate_limiter::global_rate_limiter(&exempt, cfg.rate_limit);

        // With tenancy the switch is the platform's: one for every tenant.
        let maintenance_db = tenancy
            .as_ref()
            .map_or_else(|| db.clone(), |state| state.platform().clone());
        Ok(AppStack {
            tera,
            maintenance: web::Data::new(maintenance::Maintenance::new(maintenance_db)),
            db,
            tenancy,
            env: cfg.env,
            context_injector,
            locales,
            known_langs,
            locale_selector: self.locale_selector.clone(),
            themes: std::sync::Arc::new(theme_stack),
            configure_fn: self.configure_fn.map(std::sync::Arc::new),
            api_docs,
            module_routes: self.modules.iter().filter_map(|m| m.routes).collect(),
            model_routes: self.model_routes.clone(),
            rate_limit,
            page_contexts: web::Data::new(page_contexts),
            user_reader: auth::UserReader(self.user_reader),
            grants_loader: self.grants_loader.clone(),
            catalog: web::Data::new(grants::Catalog::build(&self.modules, &{
                let mut permissions = self.permissions.clone();
                if self.audit_runtime.is_some() {
                    permissions.push(audit::READ_PERMISSION);
                }
                permissions
            })),
            enabled_modules,
            config_installs,
            cfg,
            audit: self.audit_runtime.clone(),
        })
    }
}

/// How [`FrameworkApp::into_stack`] loads templates.
#[derive(Clone, Copy)]
pub(crate) enum TemplateMode {
    Lenient,
    Strict,
}

/// What the audit log's jobs need: the log, where its chains are, the
/// config (for mail) and the admin roles (the digest's recipients).
type AuditJobs = (
    std::sync::Arc<audit::Audit>,
    audit::jobs::Chains,
    std::sync::Arc<config::Config>,
    Option<fn() -> Vec<&'static str>>,
);

/// The shared, cloneable state every worker's [`App`] is built from.
#[derive(Clone)]
pub(crate) struct AppStack {
    tera: Tera,
    db: SqlitePool,
    /// The maintenance switch, shared by every worker so its cache is too.
    maintenance: web::Data<maintenance::Maintenance>,
    env: Env,
    cfg: std::sync::Arc<config::Config>,
    context_injector: Option<std::sync::Arc<ContextInjectorFn>>,
    locales: std::collections::HashMap<String, serde_json::Value>,
    known_langs: Vec<String>,
    locale_selector: i18n::LocaleSelector,
    themes: std::sync::Arc<themes::ThemeStack>,
    configure_fn: Option<std::sync::Arc<ConfigureFn>>,
    api_docs: Option<std::sync::Arc<models::openapi::ApiDocs>>,
    module_routes: Vec<fn(&mut web::ServiceConfig)>,
    model_routes: Option<ModelRoutesFn>,
    rate_limit: rate_limiter::RateLimit<rate_limiter::ProxyIpExceptPaths>,
    page_contexts: web::Data<PageContexts>,
    user_reader: auth::UserReader,
    grants_loader: grants::GrantsLoader,
    catalog: web::Data<grants::Catalog>,
    enabled_modules: modules::EnabledModules,
    config_installs: Vec<modules::ParsedConfig>,
    tenancy: Option<web::Data<tenancy::TenancyState>>,
    /// The audit log, when the app has one.
    audit: Option<std::sync::Arc<audit::Audit>>,
}

impl AppStack {
    /// Whether the app has the audit log.
    pub(crate) fn has_audit(&self) -> bool {
        self.audit.is_some()
    }

    /// What a command gets.
    pub(crate) fn command_ctx(&self, args: Vec<String>) -> modules::CommandCtx {
        modules::CommandCtx {
            data: web::Data::new(self.app_data()),
            args,
            configs: self.config_installs.clone(),
            tenancy: self.tenancy.as_ref().map(|state| state.registry.clone()),
            audit: self.audit.clone(),
        }
    }

    /// What handlers (and commands) get as `web::Data<AppData>`.
    pub(crate) fn app_data(&self) -> AppData {
        AppData {
            tera: self.tera.clone(),
            db: self.db.clone(),
            env: self.cfg.env,
            domain: self.cfg.domain.clone(),
            protocol: self.cfg.protocol.clone(),
            smtp_from: self.cfg.mail_from().to_string(),
            email_verification_enabled: self.cfg.email_verification_enabled,
            config: self.cfg.clone(),
            context_injector: self.context_injector.clone(),
            locales: self.locales.clone(),
            locale_selector: self.locale_selector.clone(),
            themes: self.themes.clone(),
        }
    }

    /// One worker's application: the full middleware stack and every route,
    /// in production order.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn app(
        &self,
    ) -> App<
        impl actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = ServiceResponse<impl actix_web::body::MessageBody + use<>>,
            Error = actix_web::Error,
            InitError = (),
        > + use<>,
    > {
        let env = self.env;
        let cfg = self.cfg.clone();
        let locale_selector = self.locale_selector.clone();
        let theme_stack = self.themes.clone();
        let configure_fn = self.configure_fn.clone();
        let api_docs = self.api_docs.clone();
        let module_routes = self.module_routes.clone();
        let model_routes = self.model_routes.clone();
        let global_rate_config = self.rate_limit.clone();
        let request_selector = locale_selector.clone();
        let request_known_langs = self.known_langs.clone();
        let config_installs = self.config_installs.clone();
        let has_users = self.user_reader.0.is_some();
        let tenancy = self.tenancy.clone();
        let audit = self.audit.clone();
        let mut app = App::new()
            .app_data(self.page_contexts.clone())
            .app_data(self.user_reader)
            .app_data(self.grants_loader.clone())
            .app_data(self.catalog.clone())
            .app_data(self.enabled_modules.clone())
            .app_data(self.maintenance.clone())
            .app_data(web::Data::new(self.app_data()))
            // Read by `rate_limiter::client_ip` — the rate limiters and the
            // request span's `client.address` — to decide whose forwarding
            // headers to believe. App-level data, so the outermost middleware
            // (the global rate limiter) sees it too.
            .app_data(self.cfg.trusted_proxies.clone())
            // The audit log's who/how for everything the request records
            // (see `audit::context`). Innermost, so the handler runs inside
            // it; only in an app with the audit log.
            .wrap(actix_web::middleware::Condition::new(
                audit.is_some(),
                actix_web::middleware::from_fn(audit::context::middleware),
            ))
            // Maintenance mode (see `maintenance`). Innermost, so it sees the
            // path normalized and without a language prefix, and its page
            // still gets the CSP nonce, compression and the request span.
            .wrap(actix_web::middleware::from_fn(maintenance::middleware))
            // Resolve the request language (and in Path mode strip a
            // /{lang} prefix) before any routing happens.
            .wrap_fn(move |mut req, srv| {
                i18n::apply_request_locale(&request_selector, &request_known_langs, &mut req);
                srv.call(req)
            })
            // Tenancy: which site (portal, tenant) the host names, and the
            // cross-origin guard. Passes everything through in an app
            // without tenancy. After `NormalizePath`, inside `ErrorHandlers`
            // (an unknown host gets the themed 404) and before the
            // maintenance switch, which reads the site.
            .wrap(actix_web::middleware::from_fn(tenancy::host::middleware))
            .wrap(NormalizePath::trim())
            .wrap(
                ErrorHandlers::new()
                    .handler(StatusCode::INTERNAL_SERVER_ERROR, render_error_page)
                    .handler(StatusCode::NOT_FOUND, render_error_page)
                    .handler(StatusCode::BAD_REQUEST, render_error_page)
                    .handler(StatusCode::UNAUTHORIZED, render_error_page)
                    .handler(StatusCode::FORBIDDEN, render_error_page),
            )
            // Mints this request's script nonce and attaches the matching
            // Content-Security-Policy to whatever comes back. Outside
            // `ErrorHandlers`, so the themed error page is covered by the
            // same policy and carries the same nonce.
            .wrap_fn(move |req, srv| {
                let nonce = ScriptNonce::generate();
                req.extensions_mut().insert(nonce.clone());
                let fut = srv.call(req);
                async move { apply_csp(env, nonce, fut.await?).await }
            })
            // Pages are never kept by the browser, so back/forward asks the
            // server again (see `apply_page_cache_control`). Outside
            // `ErrorHandlers`, so the themed error page is covered too.
            .wrap_fn(|req, srv| {
                let fut = srv.call(req);
                async move {
                    let mut res = fut.await?;
                    apply_page_cache_control(&mut res);
                    Ok(res)
                }
            })
            // Echoes the request's correlation id back to the caller, so a
            // user reporting "it broke" can quote the id that finds the
            // exact request in the logs. Registered *outside*
            // `ErrorHandlers`, because the error page is a fresh response
            // and would drop a header set beneath it.
            .wrap_fn(|req, srv| {
                let request_id = req.extensions().get::<RequestId>().copied();
                let fut = srv.call(req);
                async move {
                    let mut res = fut.await?;
                    if let Some(request_id) = request_id
                        && let Ok(value) = request_id.to_string().parse()
                    {
                        res.headers_mut().insert(
                            actix_web::http::header::HeaderName::from_static("x-request-id"),
                            value,
                        );
                    }
                    Ok(res)
                }
            })
            // One span per request, entered for the whole response
            // including the body stream — so every log line inside a
            // handler carries its `request_id`, `http.route` and (under
            // the `otel` feature) `trace_id` without the handler doing
            // anything. See `observability::FseRootSpan` for the fields
            // and for what is deliberately never recorded.
            .wrap(TracingLogger::<observability::FseRootSpan>::new())
            // Compresses whatever the stack produced — pages, JSON, theme
            // assets, error pages. Registered outside `ErrorHandlers` so
            // the rendered error page is compressed too. Nothing was
            // compressed before this: a 77 KB page went out as 77 KB even
            // when the client asked for gzip.
            .wrap(actix_web::middleware::Compress::default())
            // Cross-origin access, off unless `CORS_ALLOWED_ORIGINS` says
            // otherwise. Inside `security_headers` and the rate limiter, so
            // a preflight is counted and hardened like any other request.
            .wrap(cors_middleware(&cfg.cors))
            .wrap(security_headers())
            // Outermost layer: reject per-IP floods before any routing or
            // request processing happens. Shared buckets across workers.
            .wrap(global_rate_config.clone());

        // Liveness/readiness probes, registered first so they exist even
        // if an app registers nothing. An app can still override either by
        // claiming the same path in `configure`, since actix matches in
        // registration order — but these come first precisely so a
        // deployment always has something to probe.
        app = app.configure(health_routes);

        // Modules' configuration (`web::Data<TheirConfig>`).
        for config in config_installs {
            app = app.configure(move |cfg| (config.install)(cfg));
        }

        if let Some(audit) = &audit {
            app = app.app_data(web::Data::from(audit.clone()));
        }

        if let Some(tenancy) = tenancy {
            app = app.app_data(tenancy.clone());
            return app
                .service(portal_scope(env, theme_stack.clone()))
                .service(tenant_scope(
                    env,
                    theme_stack,
                    tenancy.def.tenant_routes,
                    configure_fn,
                    api_docs,
                    module_routes,
                    model_routes,
                    audit.is_some(),
                ));
        }

        if let Some(ref configure_fn) = configure_fn {
            let cf = configure_fn.clone();
            app = app.configure(move |cfg| (cf)(cfg));
        }

        // The admin settings page (see `settings`), after the app's routes
        // so an app can replace it. It needs the signed-in user, which needs
        // the app's role type (`FrameworkApp::models`).
        if has_users {
            app = app.configure(settings::routes);
            // The Protokoll (see `audit`), likewise.
            if audit.is_some() {
                app = app.configure(audit::routes::routes);
            }
        }

        // API documentation, after the app's routes so an app can supply
        // its own `/api/docs` page.
        if let Some(ref docs) = api_docs {
            let routes = models::openapi::routes(docs.clone());
            app = app.configure(routes);
        }

        // Module routes mount after the app's (app wins on a path
        // conflict) and before generated CRUD (a module can override the
        // generated endpoints of its own models).
        for module_cfg in &module_routes {
            app = app.configure(*module_cfg);
        }

        // Generated model CRUD (see `FrameworkApp::models`). Mounted
        // after the app's own routes, so on a path conflict the
        // hand-written route wins — that's the override mechanism.
        if let Some(ref model_routes) = model_routes {
            let mr = model_routes.clone();
            app = app.configure(move |cfg| (mr)(cfg));
        }

        // Public uploaded files (see `uploads::save_upload`, which returns
        // `/uploads/...` paths). Registered after the app's own routes so
        // an app route wins on conflict. `actix-files` rejects path
        // traversal, and only this directory is exposed — private files
        // (`data/`) stay unreachable. Created up front so a fresh
        // checkout/container without any uploads yet doesn't log an
        // `actix_files` error on every worker at boot.
        let _ = std::fs::create_dir_all("./uploads");
        // Everything no route claimed: theme assets, child theme first
        // (in dev, the themes' dev servers get the first try).
        app.service(uploads_service())
            .default_service(asset_route(env, theme_stack))
    }
}

/// Serves what no route claimed: theme assets, child theme first (in dev,
/// the themes' dev servers get the first try), else 404.
fn asset_route(env: Env, assets: std::sync::Arc<themes::ThemeStack>) -> actix_web::Route {
    web::to(move |req: actix_web::HttpRequest| {
        let assets = assets.clone();
        async move {
            if env == Env::Dev {
                for server in assets.dev_servers() {
                    if let Ok(res) = forward_to_dev_server(server, &req).await {
                        return Ok::<HttpResponse, actix_web::Error>(res);
                    }
                }
            }
            let path = req.path().trim_start_matches('/');
            Ok(serve_asset(&assets, path, req.method().as_str())
                .unwrap_or_else(|_| HttpResponse::NotFound().finish()))
        }
    })
}

/// Whether the request's site (see [`tenancy::Site`]) is the portal (`true`)
/// or a tenant (`false`).
fn site_guard(portal: bool) -> impl actix_web::guard::Guard {
    actix_web::guard::fn_guard(move |ctx| match ctx.req_data().get::<tenancy::Site>() {
        Some(tenancy::Site::Portal(_)) => portal,
        Some(tenancy::Site::Tenant(_)) => !portal,
        None => false,
    })
}

/// The portal's routes, with tenancy: its own pages, the auth module's
/// flows on the platform database (accounts are portal accounts, so the
/// signed-in user is read as a [`structs::DefaultRole`]), and the operator's
/// admin settings.
fn portal_scope(
    env: Env,
    theme_stack: std::sync::Arc<themes::ThemeStack>,
) -> actix_web::Scope<
    impl actix_web::dev::ServiceFactory<
        actix_web::dev::ServiceRequest,
        Config = (),
        Response = ServiceResponse,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    web::scope("")
        .guard(site_guard(true))
        .app_data(auth::UserReader(Some(
            auth::read_current_user::<structs::DefaultRole>,
        )))
        .configure(tenancy::portal::mount)
        .configure(auth_module::mount::<structs::DefaultRole>)
        .configure(settings::routes)
        .default_service(asset_route(env, theme_stack))
}

/// A tenant's routes, with tenancy: everything the app declares (its own
/// routes first, so they win), the tenant's sign-in and member pages, API
/// docs, modules and the generated CRUD. No uploads yet (they would need a
/// directory per tenant) and no admin settings (the operator's, on the
/// portal).
#[allow(clippy::too_many_arguments)]
fn tenant_scope(
    env: Env,
    theme_stack: std::sync::Arc<themes::ThemeStack>,
    tenant_routes: fn(&mut web::ServiceConfig),
    configure_fn: Option<std::sync::Arc<ConfigureFn>>,
    api_docs: Option<std::sync::Arc<models::openapi::ApiDocs>>,
    module_routes: Vec<fn(&mut web::ServiceConfig)>,
    model_routes: Option<ModelRoutesFn>,
    audit: bool,
) -> actix_web::Scope<
    impl actix_web::dev::ServiceFactory<
        actix_web::dev::ServiceRequest,
        Config = (),
        Response = ServiceResponse,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    let mut scope = web::scope("").guard(site_guard(false));
    if let Some(configure_fn) = configure_fn {
        scope = scope.configure(move |cfg| (configure_fn)(cfg));
    }
    scope = scope.configure(tenant_routes);
    // The tenant's Protokoll (see `audit`), after the app's routes.
    if audit {
        scope = scope.configure(audit::routes::routes);
    }
    if let Some(docs) = api_docs {
        scope = scope.configure(models::openapi::routes(docs));
    }
    for module_cfg in module_routes {
        scope = scope.configure(module_cfg);
    }
    if let Some(model_routes) = model_routes {
        scope = scope.configure(move |cfg| (model_routes)(cfg));
    }
    scope.default_service(asset_route(env, theme_stack))
}

/// Creates the `SQLite` database file if needed, connects the pool, runs
/// migrations (embedded ones when supplied, otherwise loaded from
/// `MIGRATIONS_DIR`, default `./migrations`) and sets the connection pragmas.
///
/// Panics on any database failure: booting without a working, migrated
/// database would only fail later on the first request.
async fn init_db(
    cfg: &config::Config,
    embedded_migrator: Option<sqlx::migrate::Migrator>,
) -> std::io::Result<SqlitePool> {
    let database_url = cfg.database_url.as_str();
    let db_file = database_url.trim_start_matches("sqlite:");

    if let Some(dir) = std::path::Path::new(db_file).parent() {
        fs::create_dir_all(dir)?;
    }

    if !std::path::Path::new(db_file).exists() {
        fs::File::create(db_file)?;
    }

    // Pragmas belong on the *connect options*, not on one connection out of
    // the pool: `foreign_keys` and `synchronous` are per-connection settings in
    // SQLite, so running them once against the pool would configure whichever
    // connection answered and leave the other nine alone. (sqlx already
    // defaults `foreign_keys` on and a 5s busy timeout; both are set here
    // explicitly so the guarantee is visible rather than inherited.)
    //
    // `synchronous = NORMAL` is the standard pairing with WAL: fsync happens at
    // checkpoints instead of every commit. WAL keeps the database consistent
    // across a process crash; only a host power loss can cost the last
    // transactions, which is the accepted trade for an order-of-magnitude
    // faster write path.
    let connect_options = sqlite_options(database_url).expect("Failed to parse DATABASE_URL");

    let db_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(connect_options)
        .await
        .expect("Failed to create database pool");

    // Prefer migrations embedded in the binary (via `.migrator(...)`); fall
    // back to reading them from disk at runtime when none were supplied.
    let migrator = if let Some(migrator) = embedded_migrator {
        migrator
    } else {
        sqlx::migrate::Migrator::new(std::path::Path::new(&cfg.migrations_dir))
            .await
            .expect("Failed to load migrations")
    };
    // Migrations run on a dedicated connection with foreign-key enforcement
    // OFF: fse's table-rebuild migrations DROP the old table, and with
    // enforcement on that DROP fires child tables' ON DELETE actions (CASCADE
    // silently wipes their rows, RESTRICT fails the deploy). sqlx wraps each
    // migration in a transaction, where `PRAGMA foreign_keys` is a silent
    // no-op, so it must be a connection-level setting — the app pool keeps
    // enforcement on as before.
    {
        use sqlx::{ConnectOptions, Connection};
        let mut conn = database_url
            .parse::<sqlx::sqlite::SqliteConnectOptions>()
            .expect("Failed to parse database url")
            .foreign_keys(false)
            .connect()
            .await
            .expect("Failed to open migration connection");
        migrator
            .run(&mut conn)
            .await
            .expect("Failed to run database migrations");
        let violations: Vec<(String, String)> =
            sqlx::query_as("SELECT \"table\", parent FROM pragma_foreign_key_check")
                .fetch_all(&mut conn)
                .await
                .expect("Failed to run foreign_key_check");
        if !violations.is_empty() {
            eprintln!(
                "WARNING: database has {} foreign key violation(s) after migrations \
                 (first: table `{}` references missing `{}` row)",
                violations.len(),
                violations[0].0,
                violations[0].1
            );
        }
        conn.close().await.ok();
    }

    settings::ensure_table(&db_pool)
        .await
        .expect("Failed to create the fse_settings table");

    Ok(db_pool)
}

/// The connection settings every database of the app gets (see
/// [`init_db`] for why each one).
pub(crate) fn tune_sqlite(
    options: sqlx::sqlite::SqliteConnectOptions,
) -> sqlx::sqlite::SqliteConnectOptions {
    options
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5))
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
}

/// `url` parsed, with [`tune_sqlite`]'s settings.
pub(crate) fn sqlite_options(url: &str) -> Result<sqlx::sqlite::SqliteConnectOptions, sqlx::Error> {
    Ok(tune_sqlite(url.parse()?))
}

/// Runs `migrator` on one connection of `pool` with foreign-key enforcement
/// off (see [`init_db`] for why), then reports foreign-key violations and
/// turns enforcement back on before the connection returns to the pool. On
/// one pooled connection rather than a fresh one, so it works for in-memory
/// databases too.
///
/// # Errors
///
/// The migration's or the database's failure, as text.
pub(crate) async fn migrate_on(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), String> {
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    let migrated = migrator.run_direct(&mut *conn).await;
    let violations: Result<Vec<(String, String)>, sqlx::Error> =
        sqlx::query_as("SELECT \"table\", parent FROM pragma_foreign_key_check")
            .fetch_all(&mut *conn)
            .await;
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    migrated.map_err(|e| e.to_string())?;
    if let Some((table, parent)) = violations.map_err(|e| e.to_string())?.first() {
        warn!(
            table = %table,
            parent = %parent,
            "database has foreign key violations after migrations"
        );
    }
    Ok(())
}

/// What [`AppData::db`] is in an app with tenancy: an empty in-memory
/// database that refuses every write (`PRAGMA query_only`). Every tenant has
/// its own database and the right one is `req.db()`; code that still uses
/// `data.db` fails ("no such table") instead of reading or writing the wrong
/// data — and can't even create a table that all tenants would share.
pub(crate) fn closed_pool() -> SqlitePool {
    use std::str::FromStr as _;
    let options = sqlx::sqlite::SqliteConnectOptions::from_str("sqlite::memory:")
        .expect("`sqlite::memory:` is a valid URL")
        .pragma("query_only", "ON");
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(options)
}

/// Registers the app's cron jobs (on their own DB pool, or `given` — the
/// closed pool with tenancy) and starts the scheduler if any job was added.
/// Panics on failure — see [`FrameworkApp::run`].
async fn start_cron_scheduler(
    cronjobs_fn: Option<CronjobsFn>,
    module_crons: Vec<modules::ModuleCronFn>,
    database_url: &str,
    given: Option<SqlitePool>,
    audit_jobs: Option<AuditJobs>,
) {
    let mut sched = JobScheduler::new()
        .await
        .expect("Failed to create job scheduler");

    // The audit log's own: checkpoints, retention, the digest.
    if let Some((audit, chains, cfg, admin_roles)) = audit_jobs {
        audit::jobs::install(&sched, audit, chains, cfg, admin_roles)
            .await
            .expect("Failed to add the audit log's jobs");
    }

    if cronjobs_fn.is_some() || !module_crons.is_empty() {
        let cron_db_pool = match given {
            Some(pool) => pool,
            None => SqlitePool::connect(database_url)
                .await
                .expect("Failed to create cron database pool"),
        };

        // Modules first, app second — purely cosmetic for job ordering; every
        // job carries its own schedule.
        for module_cron in module_crons {
            (module_cron)(sched.clone(), cron_db_pool.clone())
                .await
                .expect("Failed to add module cron jobs");
        }
        if let Some(cronjobs_fn) = cronjobs_fn {
            (cronjobs_fn)(sched.clone(), cron_db_pool)
                .await
                .expect("Failed to add cron jobs");
        }
    }

    let has_jobs = sched
        .time_till_next_job()
        .await
        .expect("Failed to check for jobs")
        .is_some();

    if has_jobs {
        sched.start().await.expect("Failed to start cron scheduler");
        info!("Cron scheduler started.");
    } else {
        info!("No cronjobs. Cron scheduler not started.");
    }
}

/// The value following `flag` on the command line, e.g.
/// `./app help`: every command with its one-line description.
fn print_commands(commands: &[modules::Command]) {
    println!("Usage: run without arguments to serve, or with a command:\n");
    let width = commands.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for command in commands {
        println!("    {:width$}  {}", command.name, command.about);
    }
    if commands.is_empty() {
        println!("    (this app has no commands)");
    }
    println!("\nFlags: --routes, --hash-password <password>");
}

/// `--hash-password hunter2`.
fn flag_value(flag: &str) -> Option<String> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
            return Some(value.to_string());
        }
    }
    None
}

/// `--hash-password <password>`: prints an Argon2 hash for pasting into a
/// database row, then exits.
fn run_hash_password(password: &str) -> std::io::Result<()> {
    match auth::hash_password(password) {
        Ok(hash) => {
            println!("{hash}");
            Ok(())
        }
        Err(e) => Err(std::io::Error::other(format!("hashing failed: {e}"))),
    }
}

/// Builds the CORS middleware for `config`.
///
/// [`config::CorsConfig::Disabled`] still returns a middleware — one that adds
/// nothing — because Actix needs a single concrete type here, and a
/// permissive-by-omission default would be the wrong way round.
///
/// [`FrameworkApp::run`] wraps this around the whole app. It is public so an
/// app can also mount a *different* policy on one scope — a public `/api` that
/// any origin may read, inside a site that is otherwise same-origin:
///
/// ```ignore
/// cfg.service(
///     web::scope("/api")
///         .wrap(full_stack_engine::cors_middleware(&CorsConfig::Any))
///         .service(public_feed),
/// );
/// ```
pub fn cors_middleware(config: &config::CorsConfig) -> actix_cors::Cors {
    match config {
        // `Cors::default()` is the restrictive one: no origin is allowed, so
        // no CORS headers are emitted and the browser's same-origin rule
        // stands, exactly as if this middleware were absent.
        config::CorsConfig::Disabled => actix_cors::Cors::default(),
        config::CorsConfig::Any => actix_cors::Cors::default()
            .allow_any_origin()
            .allow_any_method()
            .allow_any_header()
            // Deliberately no `supports_credentials`: a wildcard origin with
            // credentials is rejected by browsers, and permitting it would let
            // any site read a logged-in user's data.
            .max_age(3600),
        config::CorsConfig::Origins(origins) => {
            let mut cors = actix_cors::Cors::default()
                .allow_any_method()
                .allow_any_header()
                // Named origins are an explicit trust decision, so a browser
                // may send the session cookie with the request.
                .supports_credentials()
                .max_age(3600);
            for origin in origins {
                cors = cors.allowed_origin(origin);
            }
            cors
        }
    }
}

/// Hardened response headers applied to every response. The Content-Security-
/// Policy is **not** here: it carries a per-request nonce in production, so it
/// is built per response by [`content_security_policy`].
fn security_headers() -> DefaultHeaders {
    DefaultHeaders::new()
        .add(("X-Content-Type-Options", "nosniff"))
        .add(("X-Frame-Options", "DENY"))
        .add(("Referrer-Policy", "strict-origin-when-cross-origin"))
}

/// A per-request script nonce, put in the request's extensions. The response
/// pipeline writes it into the theme's own `<script>` tags (see
/// [`stamp_template_scripts`]) and names it in the policy header.
#[derive(Clone)]
pub struct ScriptNonce(pub String);

impl ScriptNonce {
    /// 128 bits of randomness as hex — the minimum the CSP specification asks
    /// for, and safe to drop straight into an HTML attribute without escaping.
    ///
    /// Public so an app writing its own middleware around
    /// [`apply_csp`] can mint one the same way the framework does.
    #[must_use]
    pub fn generate() -> Self {
        use rand::RngCore as _;
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        // Hex rather than base64 to avoid a dependency; 32 chars, still 128
        // bits of entropy, and attribute-safe by construction.
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        Self(out)
    }
}

/// The policy for one response.
///
/// In production `script-src` names the request's nonce instead of allowing
/// `'unsafe-inline'`, which is the difference between "an injected `<script>`
/// runs" and "an injected `<script>` is refused by the browser". Astro's
/// inline hydration scripts keep working because the theme's templates carry
/// the nonce on each of them (see [`stamp_template_scripts`]); markup that
/// arrives through a context value never does.
///
/// `style-src` keeps `'unsafe-inline'`. A nonce cannot cover `style="..."`
/// attributes — those are governed by `style-src-attr` — and Astro and Tailwind
/// both emit them, so removing it would break pages while buying far less than
/// the script-side change does.
///
/// Dev keeps `'unsafe-inline'` and adds `'unsafe-eval'` plus the theme dev
/// server's websocket: HMR needs both, and pages proxied straight from the dev
/// server never pass through the renderer that applies nonces.
fn content_security_policy(env: Env, nonce: &ScriptNonce) -> String {
    if env == Env::Dev {
        "default-src 'self'; \
         script-src 'self' 'unsafe-inline' 'unsafe-eval'; \
         style-src 'self' 'unsafe-inline'; \
         font-src 'self'; \
         img-src 'self' data:; \
         object-src 'none'; \
         connect-src 'self' ws://localhost:4321 http://localhost:4321 ws://127.0.0.1:4321 http://127.0.0.1:4321 ws://0.0.0.0:4321 http://0.0.0.0:4321; \
         frame-ancestors 'none'; \
         base-uri 'self'; \
         form-action 'self';"
            .to_string()
    } else {
        format!(
            "default-src 'self'; \
             script-src 'self' 'nonce-{nonce}'; \
             style-src 'self' 'unsafe-inline'; \
             font-src 'self'; \
             img-src 'self' data:; \
             object-src 'none'; \
             frame-ancestors 'none'; \
             base-uri 'self'; \
             form-action 'self';",
            nonce = nonce.0
        )
    }
}

/// Attaches the request's Content-Security-Policy and, for HTML, fills the
/// request's nonce into the theme's `<script>` tags.
///
/// One interception point for both halves of the same mechanism: a policy
/// naming a nonce and a body carrying it must never disagree, and doing it here
/// covers every HTML response — rendered pages, the themed error page, and
/// pages proxied from a theme dev server — without the renderer or any handler
/// knowing about CSP.
///
/// The body is *not* scanned for `<script` tags to stamp. Which tags deserve
/// the nonce was decided when the templates were loaded
/// ([`stamp_template_scripts`]): those tags carry a per-process placeholder,
/// and only the placeholder is replaced here. A `<script>` that reached the
/// page through a context value — a `| safe` of user input, HTML built in a
/// handler — has no placeholder, gets no nonce, and is refused.
#[doc(hidden)]
pub async fn apply_csp<B>(
    env: Env,
    nonce: ScriptNonce,
    res: ServiceResponse<B>,
) -> Result<ServiceResponse<actix_web::body::BoxBody>, actix_web::Error>
where
    B: MessageBody + 'static,
{
    let header = actix_web::http::header::CONTENT_SECURITY_POLICY;
    // An HTML body is the only kind that can contain a `<script>` tag, and
    // rewriting anything else would corrupt it.
    let is_html = res
        .headers()
        .get(actix_web::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    // Only when nothing more specific was set: the uploads mount serves a
    // `sandbox` policy and `serve_asset` sets its own, and neither may be
    // overwritten with a laxer one.
    let set_policy = !res.headers().contains_key(&header);

    if !is_html {
        let mut res = res.map_into_boxed_body();
        if set_policy && let Ok(value) = content_security_policy(env, &nonce).parse() {
            res.headers_mut().insert(header, value);
        }
        return Ok(res);
    }

    let (req, res) = res.into_parts();
    let (mut res, body) = res.into_parts();
    // Pages are rendered into a complete `String` before they reach here, so
    // collecting the body costs nothing it did not already cost.
    // `B::Error` is only `Into<Box<dyn Error>>`, not `Display`, so it cannot be
    // forwarded directly — a body that fails mid-collection becomes a plain 500.
    let bytes = actix_web::body::to_bytes(body).await.map_err(|_| {
        actix_web::error::ErrorInternalServerError("failed to read the response body")
    })?;

    let body = match std::str::from_utf8(&bytes) {
        Ok(html) => actix_web::body::BoxBody::new(
            fill_template_nonces(&inject_client_router_nonce_bridge(html, &nonce), &nonce)
                .into_owned(),
        ),
        // Content-Type said HTML but the bytes are not UTF-8: pass them through
        // untouched rather than mangle them.
        Err(_) => actix_web::body::BoxBody::new(bytes),
    };

    if set_policy && let Ok(value) = content_security_policy(env, &nonce).parse() {
        res.headers_mut().insert(header, value);
    }
    // The body length changed, so a stale Content-Length would truncate it.
    res.headers_mut()
        .remove(actix_web::http::header::CONTENT_LENGTH);

    Ok(ServiceResponse::new(req, res.set_body(body)))
}

/// The placeholder the theme's own `<script>` tags carry between template
/// loading and the response: `fse-csp-` and 128 random bits, drawn once per
/// process.
///
/// It is a secret in the same sense the nonce is: it never leaves the server
/// ([`apply_csp`] replaces it in every HTML response, renders without a
/// request strip it), so markup injected into a page cannot name it — and
/// a tag that does not name it is never given the request's nonce.
fn template_nonce_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| format!("fse-csp-{}", ScriptNonce::generate().0))
}

/// The attribute [`stamp_template_scripts`] adds: ` nonce="<placeholder>"`.
fn template_nonce_attribute() -> &'static str {
    static ATTRIBUTE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ATTRIBUTE.get_or_init(|| format!(" nonce=\"{}\"", template_nonce_token()))
}

/// Marks every `<script>` tag of a template's *source* as the theme's own, so
/// it is given the request's nonce when the page is served.
///
/// The framework does this to every theme template as it loads them
/// (`ThemeStack::load_into`), which is the point: the decision "this script
/// may run" is made on the source the theme author wrote, before any context
/// value is rendered into it. Stamping the rendered output instead would hand
/// the nonce to a `<script>` injected through a `| safe` value as readily as
/// to the theme's hydration script — the policy would then stop nothing.
/// Call it yourself only for a template you add to [`AppData::tera`] by hand.
///
/// Each `<script` opening tag (followed by `>` or whitespace — `<scripting>`
/// is not one) gets ` nonce="<placeholder>"`, which [`apply_csp`] replaces
/// with the request's nonce. Left alone:
/// - tags that already declare a `nonce`;
/// - JSON data blocks (`type="application/json"`, `application/ld+json`):
///   they never execute, and the page-props placeholder is matched verbatim
///   when it is filled;
/// - anything inside a Tera `{{ }}`, `{% %}` or `{# #}`, where an inserted
///   `"` would break the expression.
///
/// The policy keeps `'self'`, so `<script src="/_astro/...">` loads with or
/// without the nonce; this exists for the *inline* ones.
#[must_use]
pub fn stamp_template_scripts(source: &str) -> std::borrow::Cow<'_, str> {
    const TAG: &[u8] = b"<script";
    if !source.contains("<script") {
        return std::borrow::Cow::Borrowed(source);
    }
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 128);
    // Everything before `copied` is already in `out`. Every index below sits
    // on an ASCII byte (`<`, `{` or the byte after a delimiter), so slicing
    // there never splits a UTF-8 character.
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let tera_close: Option<&[u8]> = if rest.starts_with(b"{{") {
            Some(b"}}")
        } else if rest.starts_with(b"{%") {
            Some(b"%}")
        } else if rest.starts_with(b"{#") {
            Some(b"#}")
        } else {
            None
        };
        if let Some(close) = tera_close {
            // Skip the whole Tera tag; an unclosed one runs to the end (Tera
            // rejects that template anyway).
            i = find_bytes(&bytes[i + 2..], close).map_or(bytes.len(), |at| i + 2 + at + 2);
            continue;
        }
        if rest.starts_with(TAG) {
            let after_tag = i + TAG.len();
            let boundary_ok = bytes
                .get(after_tag)
                .is_some_and(|b| *b == b'>' || b.is_ascii_whitespace());
            if boundary_ok {
                let tag_end =
                    find_bytes(&bytes[after_tag..], b">").map_or(bytes.len(), |at| after_tag + at);
                let tag = &source[after_tag..tag_end];
                let is_data_block =
                    tag.contains("application/json") || tag.contains("application/ld+json");
                if !tag.contains("nonce=") && !is_data_block {
                    out.push_str(&source[copied..after_tag]);
                    out.push_str(template_nonce_attribute());
                    copied = after_tag;
                }
            }
            i = after_tag;
            continue;
        }
        i += 1;
    }
    out.push_str(&source[copied..]);
    std::borrow::Cow::Owned(out)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Gives the theme's script tags in a rendered page the request's nonce.
fn fill_template_nonces<'a>(html: &'a str, nonce: &ScriptNonce) -> std::borrow::Cow<'a, str> {
    let token = template_nonce_token();
    if html.contains(token) {
        std::borrow::Cow::Owned(html.replace(token, &nonce.0))
    } else {
        std::borrow::Cow::Borrowed(html)
    }
}

/// Removes the placeholder from HTML rendered without a request (emails,
/// PDFs): there is no nonce to fill in, and the placeholder must not leave
/// the server.
pub(crate) fn strip_template_nonces(html: String) -> String {
    let token = template_nonce_token();
    if html.contains(token) {
        html.replace(template_nonce_attribute(), "")
            .replace(token, "")
    } else {
        html
    }
}

/// Keeps Astro's `<ClientRouter />` working under a per-request nonce.
///
/// The router fetches the next page, swaps its nodes into the *current*
/// document, then runs each new script by recreating the `<script>` with
/// `createElement` and copying its attributes. By then the copy has nothing
/// to copy: a browser blanks an element's `nonce` attribute the moment it is
/// inserted into a document served with a CSP header ("nonce hiding"), and
/// the original carried the *next* response's nonce anyway. The recreated
/// script has no valid nonce, the policy refuses it, and that page's
/// JavaScript silently never runs — most visible going from a bare page such
/// as /login to one with more scripts.
///
/// The bridge re-sets the current document's nonce on those scripts on
/// `astro:after-swap`: after they are inserted (so it is not hidden again)
/// and before the router copies them. Only tags still waiting to run and
/// already carrying a server-issued nonce are touched, so it trusts nothing
/// the server had not, and the page came same-origin from this server. It
/// reads its own nonce from the `nonce` *property*, which hiding leaves
/// intact.
///
/// When the last script waiting to run is an inline module, the router also
/// appends an empty `data:` module to wait on, which `script-src` rightly
/// refuses. The bridge appends a module first, using the `src` of one this
/// document already loaded from `'self'`: the router sees that one last and
/// waits on it instead, and the module map makes loading it again a no-op.
///
/// Added only to pages that render the router (it emits the
/// `astro-view-transitions-enabled` meta tag), right after that tag. It is
/// the framework's own script, so it is written with the request's nonce
/// directly.
fn inject_client_router_nonce_bridge<'a>(
    html: &'a str,
    nonce: &ScriptNonce,
) -> std::borrow::Cow<'a, str> {
    const MARKER: &str = r#"name="astro-view-transitions-enabled""#;
    const BRIDGE: &str = "(function(){var n=document.currentScript.nonce;\
if(!n||window.__fseNonceBridge)return;window.__fseNonceBridge=1;\
document.addEventListener(\"astro:after-swap\",function(){var last=null;\
document.querySelectorAll(\"script:not([data-astro-exec])\").forEach(function(s){\
if(s.hasAttribute(\"nonce\"))s.setAttribute(\"nonce\",n);\
if(s.getAttribute(\"type\")===\"module\")last=s});\
var m=document.querySelector(\"script[type=module][src][data-astro-exec]\");\
if(last&&!last.hasAttribute(\"src\")&&m){var w=document.createElement(\"script\");\
w.type=\"module\";w.src=m.getAttribute(\"src\");document.body.appendChild(w)}})})()</script>";
    let Some(at) = html.find(MARKER) else {
        return std::borrow::Cow::Borrowed(html);
    };
    let Some(tag_end) = html[at..].find('>').map(|i| at + i + 1) else {
        return std::borrow::Cow::Borrowed(html);
    };
    let mut out = String::with_capacity(html.len() + BRIDGE.len() + 64);
    out.push_str(&html[..tag_end]);
    out.push_str("<script nonce=\"");
    out.push_str(&nonce.0);
    out.push_str("\">");
    out.push_str(BRIDGE);
    out.push_str(&html[tag_end..]);
    std::borrow::Cow::Owned(out)
}

/// Probes this app's own `/healthz` over loopback and reports the result as the
/// process exit status — `Ok` for healthy, an error (exit code 1) otherwise.
///
/// Reads only `PORT`, so a broken configuration still yields a failing probe
/// rather than a confusing configuration error.
async fn run_healthcheck() -> std::io::Result<()> {
    let port = env::var("PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(8080);
    let url = format!("http://127.0.0.1:{port}/healthz");

    let response = reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .map_err(|err| std::io::Error::other(format!("{url}: {err}")))?;

    if response.status().is_success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{url}: returned {}",
            response.status()
        )))
    }
}

/// Liveness and readiness probes, for a container runtime or load balancer.
///
/// * `GET /healthz` — the process is up and serving. Touches nothing, so it
///   stays honest about liveness: a failing database must not get the container
///   killed and restarted, which would not fix anything.
/// * `GET /readyz` — the process can do useful work. Runs `SELECT 1`, so a pool
///   that cannot answer takes the instance out of rotation instead of serving
///   errors to users. Returns `503` when it fails.
///
/// Both answer `text/plain` and are excluded from the access log (see
/// [`observability::HEALTH_ROUTES`]) — a probe every few seconds would
/// otherwise be most of the log.
///
/// Registered with `configure`, **not** as a `web::scope("")`: a scope with an
/// empty prefix matches every path and answers 404 for anything it does not
/// itself route, which shadows the app's own routes and the static-asset
/// fallback. Two plain routes claim only the two paths they name.
#[doc(hidden)]
pub fn health_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/healthz",
        web::get().to(|| async { HttpResponse::Ok().content_type("text/plain").body("ok") }),
    );
    cfg.route(
        "/readyz",
        web::get().to(
            |req: actix_web::HttpRequest, data: web::Data<AppData>| async move {
                // With tenancy: the platform database, which every request needs.
                let db = req
                    .app_data::<web::Data<tenancy::TenancyState>>()
                    .map_or_else(|| data.db.clone(), |state| state.platform().clone());
                match sqlx::query_scalar::<_, i64>("SELECT 1")
                    .fetch_one(&db)
                    .await
                {
                    Ok(_) => HttpResponse::Ok().content_type("text/plain").body("ready"),
                    Err(err) => {
                        // Logged, because an instance dropping out of rotation is
                        // worth a line even though the response is terse.
                        error!("readiness check failed: {err}");
                        HttpResponse::ServiceUnavailable()
                            .content_type("text/plain")
                            .body("not ready")
                    }
                }
            },
        ),
    );
}

/// The `/uploads` static mount. Every response carries a `sandbox` CSP: the
/// site-wide policy allows `'unsafe-inline'` scripts (Astro needs it), so an
/// uploaded document that can carry script (SVG, HTML — extensions an app may
/// legitimately allow in `save_upload`) must never execute in the site's
/// origin when opened directly — that would be stored XSS. `sandbox` applies
/// when the file is the navigated document; embedded uses (`<img src=...>`)
/// are unaffected, since a subresource has no script context of its own.
#[doc(hidden)]
#[must_use]
pub fn uploads_service() -> impl actix_web::dev::HttpServiceFactory {
    web::scope("/uploads")
        .wrap(DefaultHeaders::new().add(("Content-Security-Policy", "sandbox")))
        .service(actix_files::Files::new("", "./uploads"))
}

async fn forward_to_dev_server(
    server: &str,
    req: &actix_web::HttpRequest,
) -> actix_web::Result<HttpResponse> {
    let url = format!("{server}{}", req.uri());
    debug!("Proxying request to Astro dev server: {url}");
    let response = reqwest::get(&url).await.map_err(|e| {
        error!("Failed to proxy to Astro dev server: {e}");
        actix_web::error::ErrorInternalServerError("Proxy error")
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(actix_web::error::ErrorNotFound("Not found on dev server"));
    }

    let content_type = response
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let body = response.bytes().await.map_err(|e| {
        error!("Failed to read body from Astro dev server: {e}");
        actix_web::error::ErrorInternalServerError("Body error")
    })?;

    let mut res =
        HttpResponse::build(actix_web::http::StatusCode::from_u16(status.as_u16()).unwrap());
    res.content_type(content_type);
    Ok(res.body(body))
}

/// How long a fingerprinted asset may be cached: the maximum a year, and
/// `immutable` so a browser does not even revalidate it. Safe because the
/// filename contains a hash of the contents — a changed file is a new URL.
const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
/// Everything else the theme serves. Short, and revalidated, because the URL
/// stays the same when the file changes.
const MUTABLE_CACHE_CONTROL: &str = "public, max-age=300, must-revalidate";

/// Pages: rendered from live data, so the browser must not keep them.
///
/// A browser that keeps a page shows that copy again on back/forward without
/// asking the server. Chrome reloads a history entry from its HTTP cache
/// unrevalidated, and `no-cache` doesn't change that; only `no-store` does.
/// Forms post with a full page load, so the history before a save belongs to
/// an earlier document. Going back to the list from there showed the list as
/// it was before the save. `no-store` also keeps most browsers'
/// back/forward caches from restoring the page (the default theme refreshes
/// one restored anyway). And a page seen while signed in no longer comes back
/// out of the cache after sign-out.
const PAGE_CACHE_CONTROL: &str = "no-store";

/// Sets [`PAGE_CACHE_CONTROL`] on an HTML response to a GET or HEAD request
/// that has no `Cache-Control` of its own: a handler, the asset service and
/// the maintenance page keep the policy they chose.
///
/// Not on the answer to a POST (a form shown again with its errors). A
/// browser can show that page again only from its cache, so with `no-store`
/// going back to it would show the "Confirm Form Resubmission" page instead.
fn apply_page_cache_control<B>(res: &mut ServiceResponse<B>) {
    use actix_web::http::{Method, header};
    let method = res.request().method();
    if method != Method::GET && method != Method::HEAD {
        return;
    }
    let headers = res.headers_mut();
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if is_html && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(PAGE_CACHE_CONTROL),
        );
    }
}

/// True when the asset's URL contains a content hash, so its bytes can never
/// change under the same name.
///
/// Astro emits `_astro/Layout.CwkyWajQ.css` — name, hash, extension. Matching
/// the directory rather than trying to recognise a hash keeps this honest: a
/// wrong guess here would either pin a mutable file for a year or throw away
/// the caching on every hashed one.
fn is_fingerprinted(path: &str) -> bool {
    path.starts_with("_astro/") || path.contains("/_astro/")
}

#[doc(hidden)]
pub fn serve_asset(
    themes: &themes::ThemeStack,
    path: &str,
    method: &str,
) -> actix_web::Result<HttpResponse> {
    if method != "GET" && method != "HEAD" {
        return Ok(HttpResponse::MethodNotAllowed().finish());
    }

    let contents = themes
        .asset(path)
        .ok_or_else(|| actix_web::error::ErrorNotFound("File not found"))?;

    let content_type = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream");

    // Without this every navigation re-downloaded every asset in full — a
    // 44 KB stylesheet on each page load, with nothing telling the browser it
    // was allowed to keep the copy it already had.
    let cache_control = if is_fingerprinted(path) {
        IMMUTABLE_CACHE_CONTROL
    } else {
        MUTABLE_CACHE_CONTROL
    };

    Ok(HttpResponse::Ok()
        .content_type(content_type)
        .insert_header((actix_web::http::header::CACHE_CONTROL, cache_control))
        .insert_header((
            "Content-Security-Policy",
            "default-src 'self'; \
             script-src 'self' 'unsafe-inline'; \
             style-src 'self' 'unsafe-inline'; \
             font-src 'self'; \
             img-src 'self' data:; \
             object-src 'none'; \
             frame-ancestors 'none'; \
             base-uri 'self'; \
             form-action 'self';",
        ))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("X-Frame-Options", "DENY"))
        .insert_header(("Referrer-Policy", "strict-origin-when-cross-origin"))
        .body(contents.to_vec()))
}

/// Replaces an error response with the theme's error page.
///
/// Also the hand-off point for error reporting. The rendered page is a *new*
/// response, so the failure's [`ErrorDetail`](observability::ErrorDetail) — and
/// the `actix_web::Error` it came from — would be dropped here; instead the
/// detail is recovered (from whatever `AppError::error_response` attached, or
/// from the error the response still carries, or from the status itself) and
/// re-attached to the page, where `FseRootSpan::on_request_end` logs it once
/// with its full cause chain.
// The `Result` wrapper is required by `ErrorHandlers::handler`'s signature.
#[allow(clippy::unnecessary_wraps)]
fn render_error_page<B>(res: ServiceResponse<B>) -> actix_web::Result<ErrorHandlerResponse<B>>
where
    B: MessageBody + 'static,
{
    let (req, res) = res.into_parts();
    let data = req.app_data::<web::Data<AppData>>().cloned().unwrap();
    let status = res.status();

    // With tenancy, any valid session of the site counts (a tenant's roles
    // are the app's, not `DefaultRole`'s).
    let is_logged_in = if tenancy::site(&req).is_some() {
        crate::auth::has_session(&req)
    } else {
        crate::auth::read_jwt::<crate::structs::DefaultRole>(&req).is_ok()
    };

    let (template, final_status) = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            if is_logged_in {
                ("error", StatusCode::NOT_FOUND)
            } else {
                ("public/error", StatusCode::NOT_FOUND)
            }
        }
        _ => {
            if is_logged_in {
                ("error", status)
            } else {
                ("public/error", status)
            }
        }
    };

    // Previously this read `req.extensions().get::<String>()`, which was
    // always `None`: `ResponseError::error_response` can only reach the
    // *response*'s extensions. The detailed message never actually appeared on
    // a dev error page.
    let detail = res
        .extensions()
        .get::<observability::ErrorDetail>()
        .cloned()
        .or_else(|| {
            res.error()
                .map(|err| observability::ErrorDetail::from_display(err, status))
        });

    // Dev gets the real message to debug with; prod gets the status's
    // canonical reason and nothing else, because the detailed message can
    // name tables, hosts and file paths.
    let display_error = if data.env == Env::Dev {
        detail.as_ref().map_or_else(
            || {
                final_status
                    .canonical_reason()
                    .unwrap_or("Unknown Error")
                    .to_string()
            },
            |d| d.log_message.clone(),
        )
    } else {
        final_status
            .canonical_reason()
            .unwrap_or("An unexpected error occurred")
            .to_string()
    };

    // The id the `x-request-id` header carries, so someone looking at the page
    // can quote the one string that finds this request in the logs.
    let request_id = req
        .extensions()
        .get::<RequestId>()
        .map(std::string::ToString::to_string);

    Ok(ErrorHandlerResponse::Future(Box::pin(async move {
        let mut ctx = serde_json::json!({
            "status": final_status.as_u16(),
            "error": display_error,
            "request_id": request_id,
        });

        data.inject_request_context(&req, &mut ctx);
        if let Some(injector) = &data.context_injector {
            injector(&req, &mut ctx);
        }

        let res_template = data.render_template(template, &ctx).await;
        let mut res = res_template;
        *res.status_mut() = final_status;
        // Carry the failure forward so the request span still reports it,
        // even though this response is not the one that failed.
        if let Some(detail) = detail {
            res.extensions_mut().insert(detail);
        }

        let res = ServiceResponse::new(req, res).map_into_right_body();

        Ok(res)
    })))
}

/// Loads the `.env` file, returning where it was found.
///
/// Returns the path rather than logging it, because this runs *before* the
/// subscriber exists — `RUST_LOG` and the other logging settings live in that
/// very file, so it has to be read first, and a log line emitted here would go
/// nowhere. The caller reports it once logging is up.
fn load_env_file() -> Option<std::path::PathBuf> {
    dotenv().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    static BASE_THEME: Dir<'_> =
        include_dir::include_dir!("$CARGO_MANIFEST_DIR/tests/fixtures/themes/base");
    static CHILD_THEME: Dir<'_> =
        include_dir::include_dir!("$CARGO_MANIFEST_DIR/tests/fixtures/themes/child");

    fn test_stack() -> themes::ThemeStack {
        testing::theme_stack([
            themes::Theme::embedded(&BASE_THEME),
            themes::Theme::embedded(&CHILD_THEME),
        ])
        .unwrap()
    }

    #[test]
    fn theme_templates_register_by_path_and_broken_ones_are_skipped() {
        let tera = test_stack().tera();
        let names: Vec<&str> = tera.get_template_names().collect();
        // `index.html` -> "index", `login/index.html` -> "login".
        assert!(names.contains(&"index"));
        assert!(names.contains(&"login"));
        assert!(names.contains(&"@base/login"));
        // The syntactically broken template is skipped instead of panicking.
        assert!(!names.contains(&"broken"));
    }

    #[test]
    fn load_themes_reports_broken_templates_instead_of_skipping_them() {
        let err = testing::load_themes([
            themes::Theme::embedded(&BASE_THEME),
            themes::Theme::embedded(&CHILD_THEME),
        ])
        .unwrap_err();
        assert!(
            err.contains("broken"),
            "error should name the broken template: {err}"
        );
    }

    #[test]
    fn load_themes_succeeds_when_every_template_parses() {
        let ok = themes::Theme::new(themes::ThemeManifest {
            name: "ok".into(),
            parent: None,
            version: None,
            description: None,
            modules: Vec::new(),
        })
        .with_file("index.html", "hi {{ value }}");
        let tera = testing::load_themes([ok]).unwrap();
        assert!(tera.get_template_names().any(|n| n == "index"));
    }

    #[test]
    fn child_theme_overrides_and_includes_the_parent_template() {
        let tera = test_stack().tera();
        let context =
            Context::from_serialize(serde_json::json!({ "value": "<script>alert(1)</script>" }))
                .unwrap();

        let html = tera.render("login", &context).unwrap();
        assert!(html.contains("child login"));
        assert!(
            html.contains("<html><body>login"),
            "parent template included: {html}"
        );
        // Autoescaping applies to every theme's templates.
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
        // Untouched templates come from the parent.
        assert!(tera.render("index", &context).is_ok());
    }

    #[test]
    fn serve_asset_serves_theme_files_with_hardened_headers() {
        let stack = test_stack();
        let res = serve_asset(&stack, "_astro/app.css", "GET").unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let headers = res.headers();
        assert_eq!(headers.get("Content-Type").unwrap(), "text/css");
        assert_eq!(headers.get("X-Content-Type-Options").unwrap(), "nosniff");
        assert!(headers.get("Content-Security-Policy").is_some());
        // Child assets are served too.
        assert!(serve_asset(&stack, "custom.css", "GET").is_ok());
    }

    #[test]
    fn serve_asset_rejects_non_read_methods() {
        let res = serve_asset(&test_stack(), "_astro/app.css", "POST").unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[test]
    fn serve_asset_never_exposes_templates_or_the_manifest() {
        let stack = test_stack();
        assert!(serve_asset(&stack, "no-such-file.css", "GET").is_err());
        assert!(serve_asset(&stack, "index.html", "GET").is_err());
        assert!(serve_asset(&stack, "theme.json", "GET").is_err());
    }

    /// A template source after stamping, rendered and served with `nonce`.
    fn served(source: &str, nonce: &ScriptNonce) -> String {
        fill_template_nonces(&stamp_template_scripts(source), nonce).into_owned()
    }

    #[test]
    fn template_scripts_get_the_request_nonce_once() {
        let nonce = ScriptNonce("abc123".to_string());
        // Bare inline script.
        assert_eq!(
            served("<script>hydrate()</script>", &nonce),
            r#"<script nonce="abc123">hydrate()</script>"#
        );
        // A tag with attributes keeps them.
        assert_eq!(
            served(r#"<script type="module" src="/a.js"></script>"#, &nonce),
            r#"<script nonce="abc123" type="module" src="/a.js"></script>"#
        );
        // Several tags all get it.
        let out = served("<script>a</script><script>b</script>", &nonce);
        assert_eq!(out.matches(r#"nonce="abc123""#).count(), 2);
        // Two requests, two nonces, from the same stamped source.
        let stamped = stamp_template_scripts("<script>a</script>");
        let other = ScriptNonce("def456".to_string());
        assert!(fill_template_nonces(&stamped, &other).contains(r#"nonce="def456""#));
    }

    #[test]
    fn injected_scripts_never_get_the_nonce() {
        let nonce = ScriptNonce("abc123".to_string());
        // What a `| safe` of user input puts into a rendered page: it was not
        // in the template source, so it carries no placeholder to fill.
        let page = format!(
            "{}<p><script>alert(1)</script></p>",
            stamp_template_scripts("<script>hydrate()</script>")
        );
        let out = fill_template_nonces(&page, &nonce);
        assert!(out.contains(r#"<script nonce="abc123">hydrate()</script>"#));
        assert!(out.contains("<p><script>alert(1)</script></p>"), "{out}");
        assert!(!out.contains("fse-csp-"), "{out}");
    }

    #[test]
    fn client_router_pages_get_the_nonce_bridge_with_the_request_nonce() {
        let nonce = ScriptNonce("abc123".to_string());
        let source = r#"<head><meta name="astro-view-transitions-enabled" content="true"><script>a</script></head>"#;
        let stamped = stamp_template_scripts(source);
        let out =
            fill_template_nonces(&inject_client_router_nonce_bridge(&stamped, &nonce), &nonce)
                .into_owned();
        // Right after the marker, and nonced like the theme's own scripts.
        assert!(out.contains(
            r#"content="true"><script nonce="abc123">(function(){var n=document.currentScript.nonce;"#
        ));
        assert!(out.contains("astro:after-swap"));
        assert_eq!(out.matches(r#"nonce="abc123""#).count(), 2);

        // Pages without the router are left exactly as they were.
        let plain = "<head><script>a</script></head>";
        assert!(matches!(
            inject_client_router_nonce_bridge(plain, &nonce),
            std::borrow::Cow::Borrowed(s) if s == plain
        ));
    }

    #[test]
    fn stamping_leaves_non_scripts_data_blocks_tera_and_existing_nonces_alone() {
        let unchanged = |source: &str| {
            assert_eq!(stamp_template_scripts(source), source, "{source}");
        };
        // A tag that merely starts with the same letters is not a script tag.
        unchanged("<scripting>x</scripting>");
        // An already-nonced tag is not stamped twice (which would be invalid
        // HTML and could shadow the real value).
        unchanged(r#"<script nonce="other">x</script>"#);
        // Nothing to do at all, and the word in text is not a tag.
        unchanged("<p>hi</p>");
        unchanged("use a &lt;script&gt; tag");
        // JSON data blocks never run — and the page-props placeholder must
        // stay byte-for-byte what `inject_page_props` looks for.
        unchanged(PAGE_PROPS_TAG);
        unchanged(r#"<script type="application/ld+json">{}</script>"#);
        // Inside Tera tags an inserted `"` would break the expression.
        unchanged(r#"{{ "<script>" | safe }}{% if a == "<script>" %}{% endif %}{# <script> #}"#);
        // …but a real tag after them still counts, with any UTF-8 before it.
        let out = stamp_template_scripts("{{ x }} – é <script>a</script>");
        assert!(
            out.starts_with("{{ x }} – é <script nonce=\"fse-csp-"),
            "{out}"
        );
    }

    #[test]
    fn renders_without_a_request_lose_the_placeholder() {
        let stamped = stamp_template_scripts("<p>Hi</p><script>a</script>").into_owned();
        assert!(stamped.contains("fse-csp-"));
        assert_eq!(
            strip_template_nonces(stamped),
            "<p>Hi</p><script>a</script>"
        );
    }

    #[test]
    fn page_props_are_still_filled_into_a_stamped_template() {
        let source = format!("<head>{PAGE_PROPS_TAG}<script>a</script></head>");
        let html = stamp_template_scripts(&source).into_owned();
        let out = inject_page_props(html, &serde_json::json!({ "a": 1 }));
        assert!(
            out.contains(r#"<script type="application/json" id="__fse-props__">{"a":1}</script>"#),
            "{out}"
        );
    }

    #[test]
    fn production_csp_names_the_nonce_and_drops_unsafe_inline_scripts() {
        let nonce = ScriptNonce("deadbeef".to_string());
        let prod = content_security_policy(Env::Prod, &nonce);
        assert!(
            prod.contains("script-src 'self' 'nonce-deadbeef'"),
            "{prod}"
        );
        // The whole point: an injected inline script is refused.
        assert!(
            !prod.contains("script-src 'self' 'unsafe-inline'"),
            "prod script-src must not allow inline: {prod}"
        );
        // Styles keep it: a nonce cannot cover `style="..."` attributes.
        assert!(prod.contains("style-src 'self' 'unsafe-inline'"), "{prod}");

        // Dev keeps inline + eval for HMR, and never sees a nonce.
        let dev = content_security_policy(Env::Dev, &nonce);
        assert!(dev.contains("'unsafe-eval'"), "{dev}");
        assert!(!dev.contains("nonce-"), "{dev}");
    }

    #[test]
    fn each_request_gets_a_fresh_high_entropy_nonce() {
        let a = ScriptNonce::generate();
        let b = ScriptNonce::generate();
        assert_ne!(a.0, b.0, "a reused nonce is no better than 'unsafe-inline'");
        // 128 bits as hex.
        assert_eq!(a.0.len(), 32);
        assert!(a.0.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn only_fingerprinted_assets_are_cached_forever() {
        // Astro's hashed output: the name changes when the bytes do.
        assert!(is_fingerprinted("_astro/Layout.CwkyWajQ.css"));
        assert!(is_fingerprinted("_astro/client.BhK2.js"));
        // Everything else keeps its URL across edits, so it must revalidate.
        assert!(!is_fingerprinted("favicon.ico"));
        assert!(!is_fingerprinted("images/logo.svg"));
        assert!(!is_fingerprinted("robots.txt"));
    }

    #[test]
    fn inject_page_props_fills_the_placeholder_once() {
        let html = format!("<head>{PAGE_PROPS_TAG}</head>");
        let ctx = serde_json::json!({ "rows": [1, 2], "error": null });
        let out = inject_page_props(html, &ctx);
        assert!(out.contains(r#"<script type="application/json" id="__fse-props__">{"error":null,"rows":[1,2]}</script>"#));
    }

    #[test]
    fn inject_page_props_escapes_script_breakout() {
        let html = format!("<head>{PAGE_PROPS_TAG}</head>");
        let ctx = serde_json::json!({ "evil": "</script><script>alert(1)</script>" });
        let out = inject_page_props(html, &ctx);
        assert!(!out.contains("</script><script>alert(1)"));
        // The `<` of every context value is emitted as the JSON escape <.
        assert!(out.contains("\\u003c/script>\\u003cscript>alert(1)"));
    }

    #[test]
    fn inject_page_props_leaves_pages_without_placeholder_untouched() {
        let html = "<head><title>x</title></head>".to_string();
        assert_eq!(
            inject_page_props(html.clone(), &serde_json::json!({})),
            html
        );
    }

    /// Pins every Tera form the frontend's fse-ssr compiler emits
    /// (see `fse-ssr/src/runtime.ts`). If this test breaks
    /// after a Tera upgrade, the emitter must be adapted too.
    #[test]
    fn fse_ssr_emitted_tera_grammar_renders() {
        let mut tera = Tera::default();
        tera.autoescape_on(vec![""]);
        tera.add_raw_template(
            "page",
            concat!(
                // scalar + attribute position
                "<a href=\"/users/{{ id }}\">{{ email }}</a>",
                // `??` fallback on values
                "[{{ missing | default(value='Home') }}]",
                // `{cond && <...>}` on a possibly-absent key
                "{% if error | default(value=false) %}ERR:{{ error }}{% endif %}",
                // `{!cond && <...>}` — no parens: Tera only groups math
                "{% if not missing | default(value=false) %}ANON{% endif %}",
                // combined conditions stay flat; `and` binds tighter than `or`
                "{% if flag | default(value=false) and role == 'admin' %}BOTH{% endif %}",
                // loops with comparisons, computed keys and defaults
                "{% for it0 in roles %}<option{% if it0.value == role %} selected{% endif %}>",
                "{{ t.roles[it0.value] | default(value=it0.value) }}</option>{% endfor %}",
                // `.length`
                "({{ roles | length }})",
            ),
        )
        .unwrap();

        let context = Context::from_serialize(serde_json::json!({
            "id": 7,
            "email": "a@b.c",
            "error": "boom",
            "flag": true,
            "role": "admin",
            "roles": [
                { "value": "admin" },
                { "value": "user" },
            ],
            "t": { "roles": { "admin": "Admin" } },
        }))
        .unwrap();

        let html = tera.render("page", &context).unwrap();
        assert!(html.contains("<a href=\"/users/7\">a@b.c</a>"));
        assert!(html.contains("[Home]"));
        assert!(html.contains("ERR:boom"));
        assert!(html.contains("ANON"));
        assert!(html.contains("BOTH"));
        assert!(html.contains("<option selected>Admin</option>"));
        assert!(html.contains("<option>user</option>"));
        assert!(html.contains("(2)"));
    }

    /// `TRUSTED_PROXIES` from the boot configuration reaches the outermost
    /// layer of the production stack — the global rate limiter — so behind a
    /// configured proxy every client gets its own bucket, and a client
    /// reaching the app directly cannot buy one with a header.
    #[actix_web::test]
    async fn trusted_proxies_from_the_config_key_the_global_rate_limiter() {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        settings::ensure_table(&db).await.unwrap();
        let mut cfg = testing::config("0123456789abcdef0123456789abcdef");
        cfg.rate_limit = config::RateLimitConfig {
            per_second: 1,
            burst: 1,
        };
        cfg.trusted_proxies = rate_limiter::TrustedProxies::parse("10.0.0.0/8").unwrap();
        let theme = themes::Theme::new(themes::ThemeManifest {
            name: "plain".into(),
            parent: None,
            version: None,
            description: None,
            modules: Vec::new(),
        })
        .with_file("index.html", "hi");
        let stack = FrameworkApp::new()
            .theme(theme)
            .into_stack(std::sync::Arc::new(cfg), db, TemplateMode::Strict, None)
            .unwrap();
        let app = actix_web::test::init_service(stack.app()).await;
        let call = |peer: &str, xff: &str| {
            actix_web::test::call_service(
                &app,
                actix_web::test::TestRequest::get()
                    .uri("/healthz")
                    .peer_addr(peer.parse().unwrap())
                    .insert_header(("X-Forwarded-For", xff.to_string()))
                    .to_request(),
            )
        };

        // Through the proxy: two clients, two buckets.
        assert_eq!(
            call("10.0.0.2:1", "203.0.113.1").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call("10.0.0.2:1", "203.0.113.2").await.status(),
            StatusCode::OK
        );
        // Directly: the second request is the same client, whatever it claims.
        assert_eq!(
            call("198.51.100.9:1", "203.0.113.3").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call("198.51.100.9:1", "203.0.113.4").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
