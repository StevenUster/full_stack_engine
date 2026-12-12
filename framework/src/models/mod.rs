//! The runtime model registry — the core of struct-defined apps.
//!
//! `#[model(...)]` (from `full_stack_engine_macros`, re-exported in the
//! prelude) parses a struct with the same fse-schema code the ORM uses,
//! validates the `#[model(...)]`/`#[ui(...)]` attributes at compile time, and
//! submits a [`ModelRegistration`] (or, for `link = ...` join tables, a
//! [`LinkRegistration`]) here via `inventory`. At boot [`check`] validates
//! what spans models, then [`mount_all`] mounts every generated route
//! ([`route_table`] lists them); the theme's generic templates render from the
//! same metadata, and the app's [`ModelHooks`] carry its rules. Models defined
//! in dependency crates (modules) register through the exact same path —
//! linking the crate is enough.
//!
//! Nothing in this module validates dev input: everything expressible in the
//! attributes was already checked by the macro. This module only resolves
//! conventions (permission names, paths, default column sets) that need the
//! whole picture at runtime.

use fse_schema::{ColumnDef, TableDef};
use std::sync::LazyLock;

pub mod form;
mod hooks;
pub mod openapi;
mod resource;
mod routes;

pub use routes::{RouteInfo, RouteKind, mount_all, route_table};

/// Context injector installed by [`crate::FrameworkApp::models`]: gives
/// every page what a theme needs to draw app navigation without app code.
///
/// - `nav`: `[{ "table", "href", "label", "icon", "public" }]`, ordered by
///   `nav(order = ...)`. One entry per enabled, non-nested model the
///   signed-in user may read (`<base>.read`) whose `nav` isn't `false` and
///   whose [`ModelHooks::in_nav`] agrees, plus — for everyone, signed in or
///   not — one per `public_nav(...)` public list. `label` is already
///   translated: `t.models.<table>.nav` (`public_nav` for the public entry),
///   else `t.models.<table>.title`, else the table name made readable.
/// - `nav_groups`: the same entries grouped by where the model comes from —
///   `[{ "module", "label", "entries" }]`: the app's own models first
///   (`module` and `label` null), then one group per enabled module in
///   `fse.toml` order, labelled `t.modules.<package>.title` (else the
///   module's name made readable). Groups without entries are left out.
/// - `user`: `{ "id", "role", "is_admin", "can_read_users",
///   "can_admin_settings" }` when signed in (absent otherwise).
///
/// With tenancy, a tenant's pages also get `tenant: { "name", "slug" }` and
/// `portal_url` (switching tenants, the account), and `can_admin_settings`
/// is always false there (admin settings belong to the platform operator).
/// The portal's pages get no model entries, `portal: true`, and `user` from
/// the portal account.
///
/// Only the token (and, with a grants loader, the grants the request
/// already loaded) is read here — it decides what links to show, never what
/// a request may do; every generated endpoint re-checks permissions itself.
pub fn inject_nav<R: crate::structs::Role>(
    req: &actix_web::HttpRequest,
    value: &mut serde_json::Value,
) {
    let site = crate::tenancy::site(req);
    if let Some(crate::tenancy::Site::Portal(_)) = site {
        portal_nav(req, value);
        return;
    }
    let claims = crate::auth::read_jwt::<R>(req).ok();
    // With a grants loader the page loaded the user's grants before
    // rendering (see `grants::preload`), so granted sections show too.
    let user = claims.as_ref().map(|claims| {
        let user = CurrentUser::from_claims(claims);
        match crate::grants::cached(req, user.id()) {
            Some(grants) => user.with_grants(grants),
            None => user,
        }
    });
    let nav = nav_entries(value.get("t"), user.as_ref());
    let modules = req
        .app_data::<crate::modules::EnabledModules>()
        .map_or(&[][..], |m| m.0.as_slice());
    let groups = nav_groups(value.get("t"), &nav, modules);
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    obj.insert("nav".to_string(), serde_json::Value::Array(nav));
    obj.insert("nav_groups".to_string(), serde_json::Value::Array(groups));
    if let Some(claims) = claims {
        obj.insert(
            "user".to_string(),
            serde_json::json!({
                "id": claims.sub,
                "role": claims.role.as_str(),
                "is_admin": claims.role.is_admin(),
                "can_read_users": claims.role.has_permission("users.read"),
                "can_admin_settings": site.is_none()
                    && claims.role.has_permission(crate::settings::READ_PERMISSION),
            }),
        );
        // The Protokoll's link, only in an app with the audit log.
        if crate::audit::active()
            && let Some(user) = &user
            && let Some(entry) = obj.get_mut("user").and_then(|u| u.as_object_mut())
        {
            entry.insert(
                "can_audit".to_string(),
                serde_json::json!(user.has_permission(crate::audit::READ_PERMISSION)),
            );
        }
    }
    if let Some(crate::tenancy::Site::Tenant(tenant)) = site {
        obj.insert(
            "tenant".to_string(),
            serde_json::json!({ "name": tenant.name, "slug": tenant.slug }),
        );
        obj.insert(
            "portal_url".to_string(),
            serde_json::json!(tenant.portal_url),
        );
    }
}

/// The portal's sidebar context: no model entries (the portal serves none),
/// the account as `user`.
fn portal_nav(req: &actix_web::HttpRequest, value: &mut serde_json::Value) {
    use crate::structs::{DefaultRole, Role as _};
    let claims = crate::auth::read_jwt::<DefaultRole>(req).ok();
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    obj.insert("nav".to_string(), serde_json::json!([]));
    obj.insert("nav_groups".to_string(), serde_json::json!([]));
    obj.insert("portal".to_string(), serde_json::json!(true));
    if let Some(claims) = claims {
        let operator = claims.role.is_admin();
        obj.insert(
            "user".to_string(),
            serde_json::json!({
                "id": claims.sub,
                "role": claims.role.as_str(),
                "is_admin": operator,
                "can_read_users": operator,
                "can_admin_settings": operator,
            }),
        );
    }
}

/// The sidebar entries `user` (`None`: signed out) gets, labels resolved
/// from the page's translations `t`.
fn nav_entries(
    t: Option<&serde_json::Value>,
    user: Option<&CurrentUser>,
) -> Vec<serde_json::Value> {
    let mut entries: Vec<(Option<i32>, usize, serde_json::Value)> = Vec::new();
    for (index, m) in registered_models().iter().enumerate() {
        if m.ui.disabled {
            continue;
        }
        let texts = t
            .and_then(|t| t.get("models"))
            .and_then(|ms| ms.get(&m.table.name));
        let label = |key: &str| {
            texts
                .and_then(|x| x.get(key).or_else(|| x.get("title")))
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| humanize(&m.table.name), str::to_string)
        };
        let mut push = |nav: UiNav, href: String, label: String, public: bool| {
            entries.push((
                nav.order,
                index,
                serde_json::json!({
                    "table": m.table.name,
                    "href": href,
                    "label": label,
                    "icon": nav.icon.unwrap_or("table"),
                    "public": public,
                    "krate": m.krate,
                }),
            ));
        };
        if let Some(nav) = m.ui.public_nav
            && m.ui.public_read.is_some()
        {
            push(nav, format!("/{}", m.table.name), label("public_nav"), true);
        }
        if let (Some(nav), Some(user)) = (m.ui.nav, user)
            && m.parent().is_none()
            && user.has_permission(&m.read_permission())
            && m.resource.in_nav(user)
        {
            push(nav, m.base_path(), label("nav"), false);
        }
    }
    // Ordered entries first (by order), then the rest; ties keep the
    // registration (table-name) order.
    entries.sort_by_key(|(order, index, _)| (order.is_none(), *order, *index));
    entries.into_iter().map(|(_, _, entry)| entry).collect()
}

/// `nav` grouped by module: the entries whose crate isn't an enabled
/// module (the app's own) first, then each module's, in `modules` order.
fn nav_groups(
    t: Option<&serde_json::Value>,
    nav: &[serde_json::Value],
    modules: &[(String, String)],
) -> Vec<serde_json::Value> {
    let is_module = |krate: &str| modules.iter().any(|(package, _)| package == krate);
    let mut groups = Vec::new();
    let own: Vec<&serde_json::Value> = nav
        .iter()
        .filter(|e| !e["krate"].as_str().is_some_and(is_module))
        .collect();
    if !own.is_empty() {
        groups.push(serde_json::json!({ "module": null, "label": null, "entries": own }));
    }
    for (package, name) in modules {
        let entries: Vec<&serde_json::Value> = nav
            .iter()
            .filter(|e| e["krate"].as_str() == Some(package.as_str()))
            .collect();
        if entries.is_empty() {
            continue;
        }
        let label = t
            .and_then(|t| t.get("modules"))
            .and_then(|m| m.get(package))
            .and_then(|m| m.get("title"))
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| humanize(name), str::to_string);
        groups.push(serde_json::json!({ "module": package, "label": label, "entries": entries }));
    }
    groups
}

/// `event_letters` → `Event letters`: the label of a model nobody translated.
pub(crate) fn humanize(table: &str) -> String {
    let words = table.replace('_', " ");
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

pub use hooks::{Access, ActionCx, CurrentUser, ModelHooks, Ref, RowView, SaveCx};
pub use resource::{
    Db, DbConn, DbResult, FieldError, FormData, FormErrors, LinkResource, ListQuery, ListResult,
    ModelResource, and_opt,
};

// Re-exported under stable framework paths for the code `#[model]` emits and
// for hook implementations (scopes are `Cond`s).
pub use crate::error::{AppError, AppResult};
pub use fse_orm::{Col, Cond};

// Re-exported under stable framework paths for the code `#[model]` emits.
pub use futures::future::BoxFuture;
pub use serde_json;

/// One `#[model]` struct as submitted by the macro: the fse-schema
/// `TableDef` serialized to JSON at macro-expansion time, the
/// const-constructed UI metadata, and the generated typed data access.
pub struct ModelRegistration {
    pub table_json: &'static str,
    pub ui: &'static UiModel,
    pub resource: &'static dyn ModelResource,
    /// The cargo package defining the struct — the app's or a module's.
    pub krate: &'static str,
}

inventory::collect!(ModelRegistration);

/// Struct-level app configuration from `#[model(...)]`. `None`/`false`
/// everywhere means "all conventions" — resolved by [`ModelMeta`]'s
/// accessors, never read raw by handlers.
// The bools mirror independent bare attribute flags one-to-one — grouping
// them into state enums would only obscure that mapping.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub struct UiModel {
    /// `permission = "products"` — base permission name.
    pub permission: Option<&'static str>,
    /// `path = "product-manager"` — base URL path segment.
    pub path: Option<&'static str>,
    /// `public_read` / `public_read = slug` — the unique column public
    /// read-only pages look rows up by.
    pub public_read: Option<&'static str>,
    /// `api` — expose JSON API endpoints.
    pub api: bool,
    /// `disabled` — metadata only, no generated routes.
    pub disabled: bool,
    pub no_create: bool,
    pub no_edit: bool,
    pub no_delete: bool,
    /// The column shown as a row's title — `title_field = name`, else the
    /// first visible plain text column, else the primary key (resolved by
    /// the macro).
    pub title_field: &'static str,
    /// `owner = user_id` — the column holding the owning user's id. Filled
    /// from the signed-in user on create and never part of generated forms;
    /// non-admins only see their own rows.
    pub owner: Option<&'static str>,
    /// `parent = event_id` — the foreign key to the parent model this one
    /// is nested under (routes, scope, permission base).
    pub parent: Option<&'static str>,
    /// `scoped_by = company_id` — the foreign key to the access scope each
    /// row belongs to; grants reach rows through it (see [`crate::grants`]).
    pub scoped_by: Option<&'static str>,
    /// `access_scope` / `access_scope(within = company_id)` — this model's
    /// rows are access scopes grants can name.
    pub access_scope: Option<UiAccessScope>,
    /// `no_grants` — data never grants this model's permissions; only roles
    /// in code reach it.
    pub no_grants: bool,
    /// `scoped_through = ItemCompany` — the table of the nested model whose
    /// rows file this one under one or more scopes (see [`crate::grants`]).
    pub scoped_through: Option<&'static str>,
    /// Changes are recorded in the audit log (unless `no_audit`), when the
    /// app has one (see [`crate::audit`]).
    pub audit: bool,
    /// `order_by = "-date"` — the list's default order: column, descending.
    pub order_by: Option<(&'static str, bool)>,
    /// `per_page = 25` — the list's default page size.
    pub per_page: Option<i64>,
    /// `public_order_by = "date"` — the public list's default order, when
    /// it differs from the admin list's `order_by`.
    pub public_order_by: Option<(&'static str, bool)>,
    /// The admin list's sidebar entry: `nav(order = 2, icon = "heart")` to
    /// place it, `nav = false` to leave it out. Always `None` for a nested
    /// model — its pages are reached from the parent row.
    pub nav: Option<UiNav>,
    /// `public_nav(...)` — a sidebar entry for the public list
    /// (`public_read` models only), shown to everyone, signed in or not.
    pub public_nav: Option<UiNav>,
    /// `actions(publish, archive)` — row actions, each an
    /// `async fn name(&self, cx: ActionCx<'_>)` on the model.
    pub actions: &'static [&'static str],
    /// The struct's `#[orm(relation = ...)]` fields.
    pub relations: &'static [UiRelation],
    /// One entry per database column, in declaration order.
    pub fields: &'static [UiField],
    /// The columns generated create/edit forms expose, in order — computed
    /// by the macro (visible, editable, not the pk, not `default = now`,
    /// not json, not owner/parent) and the exact set the generated
    /// `create`/`update` code binds, so the two can never drift.
    pub form_fields: &'static [&'static str],
}

/// `#[model(access_scope)]`: the model's rows are access scopes.
#[derive(Debug, Clone, Copy)]
pub struct UiAccessScope {
    /// `within = company_id` — each row lies inside a row of another access
    /// scope; a grant on that row reaches this one too.
    pub within: Option<&'static str>,
}

/// Where a model's sidebar entry goes and how it looks.
#[derive(Debug, Clone, Copy)]
pub struct UiNav {
    /// Position among the entries, lowest first. Entries without one follow
    /// those with one, in table-name order.
    pub order: Option<i32>,
    /// The icon the theme draws, by name (`calendar`, `heart`, ... — the
    /// default theme's `NavIcon` lists them). `None` is the theme's default.
    pub icon: Option<&'static str>,
}

/// One `#[orm(relation = fk)]` field and how generated pages use it.
#[derive(Debug, Clone, Copy)]
pub struct UiRelation {
    /// The relation field (`run`).
    pub field: &'static str,
    /// The foreign-key column it joins through (`run_id`).
    pub column: &'static str,
    /// The related struct (`Run`).
    pub target: &'static str,
    /// `#[ui(show)]` / `#[ui(list)]` — embed `{ id, title }` of the related
    /// row into every generated row under the field's name.
    pub show: bool,
    /// `#[ui(list)]` — also a column of the generated list.
    pub list: bool,
    /// `#[ui(show(event))]` — relations of the related row to embed one
    /// level deeper (`row.run.event.title`).
    pub with: &'static [&'static str],
}

/// Per-column UI configuration from `#[ui(...)]`, with widget defaults
/// resolved by the macro from the column type.
// Same as UiModel: one bool per independent #[ui(...)] flag.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub struct UiField {
    pub name: &'static str,
    /// `#[ui(list)]` — show in the generated list table.
    pub list: bool,
    /// `#[ui(search)]` — the list search box matches this column.
    pub search: bool,
    /// `#[ui(filter)]` — offer a list filter; the kind defaults from the
    /// column type (`#[ui(filter = range)]` etc. to choose).
    pub filter: Option<UiFilter>,
    /// `#[ui(readonly)]` — show but never edit in generated forms.
    pub readonly: bool,
    /// `#[ui(create_only)]` — a form field when creating, fixed afterwards:
    /// shown read-only on the edit page and never changed by an update.
    pub create_only: bool,
    /// `#[ui(hidden)]` — never show in generated UI or JSON. json/blob
    /// columns and secret-looking names (`password`, `*_token`, `secret`,
    /// `*_hash`, `api_key`) are hidden by default.
    pub hidden: bool,
    /// `#[ui(private)]` — shown to signed-in users (admin pages, the
    /// authenticated API) but never in `public_read` pages or the public
    /// API.
    pub private: bool,
    /// `#[ui(required)]` (or a NOT NULL column without default) — the form
    /// rejects an empty value.
    pub required: bool,
    /// `#[ui(format = date|datetime|time|number|currency)]` — rows carry a
    /// locale-formatted `{col}_display` next to the raw value.
    pub format: Option<&'static str>,
    pub widget: UiWidget,
    /// For [`UiWidget::Select`]: yields the `DbEnum`'s stored values. A fn
    /// pointer because the derive cannot see the enum's variants — only the
    /// generated `VARIANTS` const on the enum type can.
    pub options: Option<fn() -> Vec<&'static str>>,
}

/// How a `#[ui(filter)]` column filters the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiFilter {
    /// Equality, offered as a dropdown — the default for `DbEnum` and
    /// `bool` columns. Query param: the column name.
    Exact,
    /// Substring match — the default for plain text. Query param: the
    /// column name.
    Contains,
    /// Inclusive bounds — the default for numbers, dates and timestamps.
    /// Query params: `{col}_from` and `{col}_to`, either optional.
    Range,
}

impl UiFilter {
    /// The lowercase name templates switch on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UiFilter::Exact => "exact",
            UiFilter::Contains => "contains",
            UiFilter::Range => "range",
        }
    }

    /// The query-string parameters this filter reads for `column`.
    #[must_use]
    pub fn params(self, column: &str) -> Vec<String> {
        match self {
            UiFilter::Exact | UiFilter::Contains => vec![column.to_string()],
            UiFilter::Range => vec![format!("{column}_from"), format!("{column}_to")],
        }
    }
}

/// The form control a column renders as, defaulted from its SQL type
/// (`#[ui(textarea)]` upgrades a plain text column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiWidget {
    Text,
    Textarea,
    Number,
    Checkbox,
    DateTime,
    Date,
    Select,
    /// A foreign key: a select of the related model's rows the user may read.
    Relation,
    Email,
    Url,
    Json,
}

impl UiWidget {
    /// The lowercase name templates switch on.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UiWidget::Text => "text",
            UiWidget::Textarea => "textarea",
            UiWidget::Number => "number",
            UiWidget::Checkbox => "checkbox",
            UiWidget::DateTime => "datetime",
            UiWidget::Date => "date",
            UiWidget::Select => "select",
            UiWidget::Relation => "relation",
            UiWidget::Email => "email",
            UiWidget::Url => "url",
            UiWidget::Json => "json",
        }
    }
}

/// A registered model with its parsed table definition — what generic
/// handlers and templates work from.
pub struct ModelMeta {
    pub table: TableDef,
    pub ui: &'static UiModel,
    /// The generated typed data access for this model.
    pub resource: &'static dyn ModelResource,
    /// The cargo package defining the struct — the app's or a module's.
    pub krate: &'static str,
}

/// One `#[model(link = owner_col)]` join table as submitted by the macro.
pub struct LinkRegistration {
    pub table_json: &'static str,
    pub ui: &'static UiLink,
    pub resource: &'static dyn LinkResource,
}

inventory::collect!(LinkRegistration);

/// Configuration of a many-to-many join table.
#[derive(Debug, Clone, Copy)]
pub struct UiLink {
    /// `path = "managers"` — URL segment under the owner row (default: the
    /// table name).
    pub path: Option<&'static str>,
    /// The foreign key to the model that owns the links (`event_id`).
    pub owner_column: &'static str,
    /// The owning struct (`Event`).
    pub owner: &'static str,
    /// The foreign key to the linked model (`user_id`).
    pub other_column: &'static str,
    /// The linked struct (`User`).
    pub other: &'static str,
}

/// A registered join table: links rows of `ui.owner` to rows of `ui.other`.
pub struct LinkMeta {
    pub table: TableDef,
    pub ui: &'static UiLink,
    pub resource: &'static dyn LinkResource,
}

impl LinkMeta {
    /// The URL segment under the owner row (`/event-manager/{id}/{segment}`).
    #[must_use]
    pub fn segment(&self) -> &str {
        self.ui.path.unwrap_or(&self.table.name)
    }

    /// The owning model.
    ///
    /// # Panics
    ///
    /// When the owner isn't a registered model — [`check`] reports that at
    /// boot first.
    #[must_use]
    pub fn owner(&self) -> &'static ModelMeta {
        model_by_struct(self.ui.owner).expect("link owner checked at boot")
    }

    /// The linked model.
    ///
    /// # Panics
    ///
    /// As [`LinkMeta::owner`].
    #[must_use]
    pub fn other(&self) -> &'static ModelMeta {
        model_by_struct(self.ui.other).expect("link target checked at boot")
    }
}

static MODELS: LazyLock<Vec<ModelMeta>> = LazyLock::new(|| {
    let mut models: Vec<ModelMeta> = inventory::iter::<ModelRegistration>()
        .map(|reg| ModelMeta {
            table: serde_json::from_str(reg.table_json)
                .expect("table_json is written by the #[model] macro and always valid"),
            ui: reg.ui,
            resource: reg.resource,
            krate: reg.krate,
        })
        .collect();
    models.sort_by(|a, b| a.table.name.cmp(&b.table.name));
    models
});

static LINKS: LazyLock<Vec<LinkMeta>> = LazyLock::new(|| {
    let mut links: Vec<LinkMeta> = inventory::iter::<LinkRegistration>()
        .map(|reg| LinkMeta {
            table: serde_json::from_str(reg.table_json)
                .expect("table_json is written by the #[model] macro and always valid"),
            ui: reg.ui,
            resource: reg.resource,
        })
        .collect();
    links.sort_by(|a, b| a.table.name.cmp(&b.table.name));
    links
});

/// Every `#[model]` struct linked into this binary, sorted by table name.
///
/// # Panics
///
/// If two models resolve to the same table name (e.g. the same struct name in
/// an app and a module) — a conflict that cannot be seen at compile time, so
/// it fails fast here instead of behaving ambiguously.
#[must_use]
pub fn registered_models() -> &'static [ModelMeta] {
    let models = &*MODELS;
    if let Some(pair) = models
        .windows(2)
        .find(|w| w[0].table.name == w[1].table.name)
    {
        panic!(
            "two models are registered for table `{}` (structs `{}` and `{}`) — rename one \
             or set #[orm(table = \"...\")]",
            pair[0].table.name, pair[0].table.struct_name, pair[1].table.struct_name
        );
    }
    models
}

/// Every `#[model(link = ...)]` join table linked into this binary.
#[must_use]
pub fn registered_links() -> &'static [LinkMeta] {
    &LINKS
}

/// Look up a registered model by SQL table name.
#[must_use]
pub fn model(table: &str) -> Option<&'static ModelMeta> {
    registered_models().iter().find(|m| m.table.name == table)
}

/// Look up a registered model by struct name (what relations and foreign
/// keys name at compile time).
#[must_use]
pub fn model_by_struct(name: &str) -> Option<&'static ModelMeta> {
    registered_models()
        .iter()
        .find(|m| m.table.struct_name == name)
}

/// Implemented by `#[model]` for every model struct (not for `link` join
/// tables, which have no row pages of their own): ties the Rust type to the
/// table it is registered under, so code that holds the *type* can reach its
/// [`ModelMeta`] — see [`delete_as`].
pub trait Model: ModelHooks {
    /// The model's SQL table, the same value as the struct's own `TABLE`.
    const TABLE: &'static str;
}

/// Deletes row `id` of model `M` as `user`, exactly as the model's generated
/// delete route would.
///
/// A hand-written service that deletes a model's row with `M::delete` or
/// `delete_rows!` skips everything the model declares about deleting: the
/// role's permission, the `owner`/`scope`/parent visibility, `can_delete`
/// (a row locked once completed, paid or received), `before_delete` (files
/// and dependent rows cleaned up first) and `after_delete`, and the
/// [`RowDeleted`](crate::events::RowDeleted) event other modules listen to.
/// This runs all of them, in that order, through the same code the generated
/// route uses — so a rule written once on the model holds on every path.
///
/// The user is the one the request is for: in a handler, `user.current()`
/// of its `AuthUser` (which carries the user's grants), or the
/// `CurrentUser` the handler extracted.
///
/// # Errors
///
/// - [`AppError::NoAuth`] when the role lacks the model's `{base}.read` or
///   `{base}.write`, or [`ModelHooks::can_delete`] refuses (the row is kept);
/// - [`AppError::NotFound`] when there is no such row in the user's scope —
///   the same answer the route gives, so a service cannot be used to probe
///   for rows the user may not see;
/// - whatever `before_delete`, `after_delete` or an event listener returns,
///   and database errors.
pub async fn delete_as<M: Model>(db: &Db, user: &CurrentUser, id: i64) -> AppResult<()> {
    let meta = model(M::TABLE).ok_or_else(|| {
        AppError::Internal(format!("`{}` is not a registered #[model]", M::TABLE))
    })?;
    for permission in [meta.read_permission(), meta.write_permission()] {
        if !user.has_permission(&permission) {
            return Err(AppError::NoAuth);
        }
    }
    meta.resource.delete(db, Access::user(user), id).await
}

/// Whether `user` may point a foreign key at row `id` of `target` (a struct
/// name): the user needs `<target>.read` and the row must be inside the
/// target's scope for them. A target that isn't a `#[model]` is accepted —
/// the database's foreign-key constraint still guarantees the row exists.
///
/// The generated create/update calls this for every foreign-key form field,
/// so a crafted form can't attach a row to something the user can't see.
///
/// # Errors
///
/// Database errors from the target's scope query.
pub async fn ref_visible(db: &Db, user: &CurrentUser, target: &str, id: i64) -> AppResult<bool> {
    let Some(meta) = model_by_struct(target) else {
        return Ok(true);
    };
    if !user.has_permission(&meta.read_permission()) {
        return Ok(false);
    }
    Ok(meta
        .resource
        .get(db, Access::user(user), id)
        .await?
        .is_some())
}

/// The parent rows of a nested model `user` may see: `None` = no
/// restriction, `Some(ids)` = only children of these. A user without read
/// permission on the parent sees none. The generated scope of every nested
/// model ANDs this in, so a child row is never reachable — by its own
/// routes, a foreign-key select or a crafted form — when its parent isn't.
///
/// # Errors
///
/// Database errors from the parent's scope query.
pub async fn visible_parent_ids(
    db: &Db,
    user: &CurrentUser,
    parent: &str,
) -> AppResult<Option<Vec<i64>>> {
    let Some(meta) = model_by_struct(parent) else {
        return Ok(Some(Vec::new()));
    };
    if !user.has_permission(&meta.read_permission()) {
        return Ok(Some(Vec::new()));
    }
    meta.resource.visible_ids(db, Access::user(user)).await
}

/// For the code `#[model]` emits: [`visible_parent_ids`] as a condition on
/// the nested model's parent column `column` — `None` = no restriction.
/// Under a `scoped_through` parent (an item master that can be large) it is
/// a subquery the database resolves; under any other parent exactly
/// `column IN (visible_parent_ids)`. Not part of the public API.
///
/// # Errors
///
/// Database errors from the parent's scope query.
#[doc(hidden)]
pub async fn visible_parent_cond(
    db: &Db,
    user: &CurrentUser,
    parent: &str,
    column: Col<i64>,
) -> AppResult<Option<Cond>> {
    let Some(meta) = model_by_struct(parent) else {
        return Ok(Some(column.in_(Vec::new())));
    };
    if !user.has_permission(&meta.read_permission()) {
        return Ok(Some(column.in_(Vec::new())));
    }
    if meta.ui.scoped_through.is_some() {
        return meta
            .resource
            .visible_cond(db, Access::user(user), column)
            .await;
    }
    Ok(meta
        .resource
        .visible_ids(db, Access::user(user))
        .await?
        .map(|ids| column.in_(ids)))
}

fn registered(table: &str) -> AppResult<&'static ModelMeta> {
    model(table)
        .ok_or_else(|| AppError::Internal(format!("`{table}` is not a registered #[model]")))
}

/// For the code `#[model]` emits: the scope rows (by id) whose rows of
/// `table` the user may read — `None` = no restriction. Not part of the
/// public API.
#[doc(hidden)]
pub async fn grant_read_ids(
    db: &Db,
    user: &CurrentUser,
    table: &str,
) -> AppResult<Option<std::sync::Arc<[i64]>>> {
    let meta = registered(table)?;
    let Some(scope) = meta.grant_scope() else {
        return Ok(None);
    };
    crate::grants::allowed(db, user, scope, &meta.read_permission()).await
}

/// For the code `#[model]` emits: the scope rows (by id) whose rows of
/// `table` the user may change — `None` = no restriction. Not part of the
/// public API.
#[doc(hidden)]
pub async fn grant_write_ids(
    db: &Db,
    user: &CurrentUser,
    table: &str,
) -> AppResult<Option<std::sync::Arc<[i64]>>> {
    let meta = registered(table)?;
    let Some(scope) = meta.grant_scope() else {
        return Ok(None);
    };
    crate::grants::allowed(db, user, scope, &meta.write_permission()).await
}

/// For the code `#[model]` emits: whether the user's write reach on
/// `table` contains scope row `value` (a stored row's scope column, or a
/// scope row's own id). Not part of the public API.
#[doc(hidden)]
pub async fn grant_allows(db: &Db, user: &CurrentUser, table: &str, value: i64) -> AppResult<bool> {
    let meta = registered(table)?;
    let Some(scope) = meta.grant_scope() else {
        return Ok(true);
    };
    let ids = crate::grants::allowed(db, user, scope, &meta.write_permission()).await?;
    Ok(crate::grants::reaches(ids.as_ref(), value))
}

/// For the code `#[model]` emits: whether the user may change the parent
/// row `parent_id` a nested row of `table` hangs under — its children are
/// changed with the parent's write permission, so they follow its reach.
/// Not part of the public API.
#[doc(hidden)]
pub async fn grant_parent_writable(
    db: &Db,
    user: &CurrentUser,
    table: &str,
    parent_id: i64,
) -> AppResult<bool> {
    match registered(table)?.parent() {
        Some(parent) => parent.resource.grant_writable(db, user, parent_id).await,
        None => Ok(true),
    }
}

/// For the code `#[model]` emits: whether the user's grants allow creating
/// any row of `table` — under `parent_id` for a nested model. A scoped row
/// needs write reach on some scope row; a top-level scope row (a new
/// company) needs it everywhere. Not part of the public API.
#[doc(hidden)]
pub async fn grant_can_create(
    db: &Db,
    user: &CurrentUser,
    table: &str,
    parent_id: Option<i64>,
) -> AppResult<bool> {
    let meta = registered(table)?;
    if let Some(parent) = meta.parent() {
        if meta.ui.scoped_by.is_none() {
            return match parent_id {
                Some(pid) => parent.resource.grant_writable(db, user, pid).await,
                None => Ok(true),
            };
        }
        // A row with a scope of its own (a company's part of an item): under
        // a parent the user can see, filed under a scope of the write reach.
        if let Some(pid) = parent_id
            && parent
                .resource
                .get(db, Access::user(user), pid)
                .await?
                .is_none()
        {
            return Ok(false);
        }
    }
    let write = meta.write_permission();
    // `scoped_through`: the first scope row is chosen on the create form.
    let target = meta
        .scope_column_target()
        .or_else(|| meta.scope_child().and_then(ModelMeta::scope_column_target));
    Ok(match target {
        // A row filed under a scope: some scope inside the reach.
        Some(target) => crate::grants::allowed(db, user, target, &write)
            .await?
            .is_none_or(|ids| !ids.is_empty()),
        // A scope row of its own: everywhere only.
        None if meta.ui.access_scope.is_some() => crate::grants::allowed(db, user, meta, &write)
            .await?
            .is_none(),
        None => true,
    })
}

/// For the code `#[model]` emits: whether `value` may be stored in the scope
/// column of `table` (`scoped_by`, or `within` of a scope) — `Some(ok)` when
/// the user's write reach is restricted, `None` when it isn't (then the
/// usual foreign-key visibility check applies). Not part of the public API.
#[doc(hidden)]
pub async fn grant_scope_ref(
    db: &Db,
    user: &CurrentUser,
    table: &str,
    value: i64,
) -> AppResult<Option<bool>> {
    let meta = registered(table)?;
    let Some(target) = meta.scope_column_target() else {
        return Ok(None);
    };
    let ids = crate::grants::allowed(db, user, target, &meta.write_permission()).await?;
    Ok(ids.map(|ids| ids.binary_search(&value).is_ok()))
}

/// For the code `#[model]` emits: whether a new `scoped_through` row of
/// `table` may be filed under scope row `value` — inside the write reach,
/// or with an unrestricted reach a row the user may read. Not part of the
/// public API.
///
/// # Errors
///
/// Database errors.
#[doc(hidden)]
pub async fn grant_through_ref(
    db: &Db,
    user: &CurrentUser,
    table: &str,
    value: i64,
) -> AppResult<bool> {
    let meta = registered(table)?;
    let Some(target) = meta.scope_child().and_then(ModelMeta::scope_column_target) else {
        return Ok(true);
    };
    match crate::grants::allowed(db, user, target, &meta.write_permission()).await? {
        Some(ids) => Ok(ids.binary_search(&value).is_ok()),
        None => ref_visible(db, user, &target.table.struct_name, value).await,
    }
}

/// For the code `#[model]` emits: whether the rows of `table` file their
/// parent under its scopes (`scoped_through`) — then its last one can't be
/// deleted. Not part of the public API.
///
/// # Errors
///
/// `table` isn't a registered model.
#[doc(hidden)]
pub fn guards_last_scope_row(table: &str) -> AppResult<bool> {
    let meta = registered(table)?;
    Ok(meta
        .parent()
        .is_some_and(|p| p.ui.scoped_through == Some(meta.table.name.as_str())))
}

/// For the code `#[model]` emits: whether another row still points at row
/// `id` of `table` through a foreign key that keeps it (no `on_delete`, or
/// `restrict`) — deleting it would fail, so the delete answers
/// [`AppError::Conflict`] before any hook runs. Not part of the public API.
///
/// # Errors
///
/// Database errors.
#[doc(hidden)]
pub async fn still_referenced(db: &Db, table: &str, id: i64) -> AppResult<bool> {
    let meta = registered(table)?;
    let keeps = |column: &ColumnDef| {
        column.references.as_ref().is_some_and(|fk| {
            (fk.table == meta.table.struct_name || fk.table == meta.table.name)
                && !matches!(
                    fk.on_delete,
                    Some(fse_schema::OnDelete::Cascade | fse_schema::OnDelete::SetNull)
                )
        })
    };
    let tables = registered_models()
        .iter()
        .map(|m| &m.table)
        .chain(registered_links().iter().map(|l| &l.table));
    for other in tables {
        for column in other.columns.iter().filter(|c| keeps(c)) {
            // Identifiers come from the compiled-in schema, never from input.
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE {} = ?)",
                fse_schema::sql::quote_ident(&other.name),
                fse_schema::sql::quote_ident(&column.name)
            );
            let found: bool = sqlx::query_scalar(&sql).bind(id).fetch_one(db).await?;
            if found {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// For the code `#[model]` emits: a failed delete — a foreign key the
/// framework didn't know about still pointing at the row is
/// [`AppError::Conflict`] too. Not part of the public API.
#[doc(hidden)]
#[must_use]
pub fn delete_error(err: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(db) = &err
        && db.is_foreign_key_violation()
    {
        return AppError::Conflict(STILL_REFERENCED.to_string());
    }
    AppError::Db(err)
}

/// The [`AppError::Conflict`] message (and form error code) of a delete
/// refused because other rows still point at the row.
pub const STILL_REFERENCED: &str = "still_referenced";

/// For the code `#[model]` emits: every column of a row but the key, as
/// (name, value, redacted). Redacted columns (secret-looking, hidden,
/// json/blob) are compared, never recorded. Not part of the public API.
#[doc(hidden)]
pub type AuditValues = Vec<(&'static str, serde_json::Value, bool)>;

/// For the code `#[model]` emits: whether this change goes into the audit
/// log — the app has one and the model isn't `no_audit`. Not part of the
/// public API.
#[doc(hidden)]
#[must_use]
pub fn audit_on(table: &str) -> bool {
    crate::audit::active() && model(table).is_some_and(|m| m.ui.audit)
}

/// For the code `#[model]` emits: a row's title as text. Not part of the
/// public API.
#[doc(hidden)]
#[must_use]
pub fn audit_title(value: serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The scope rows a row of `table` belongs to: its `scoped_by` target, or
/// itself (and what it lies `within`) for an access scope.
fn audit_scopes(table: &str, id: i64, values: &AuditValues) -> serde_json::Value {
    let Some(meta) = model(table) else {
        return serde_json::json!([]);
    };
    let value_of = |column: &str| {
        values
            .iter()
            .find(|(name, _, _)| *name == column)
            .and_then(|(_, v, _)| v.as_i64())
    };
    let mut scopes = Vec::new();
    if meta.ui.access_scope.is_some() {
        scopes.push(serde_json::json!([meta.table.name, id]));
    }
    if let (Some(column), Some(target)) = (meta.scope_column(), meta.scope_column_target())
        && let Some(value) = value_of(column)
    {
        scopes.push(serde_json::json!([target.table.name, value]));
    }
    serde_json::Value::Array(scopes)
}

fn audit_entry(
    action: &str,
    table: &str,
    user: &CurrentUser,
    id: i64,
    title: String,
    values: &AuditValues,
) -> crate::audit::Entry {
    let entry = crate::audit::Entry::change(action)
        .on(table, id)
        .by(user.id())
        .scopes(audit_scopes(table, id, values));
    if title.is_empty() {
        entry
    } else {
        entry.titled(title)
    }
}

/// `{name: value}` of the recorded columns, and the names of the redacted
/// ones that hold something.
fn audit_snapshot(values: &AuditValues) -> serde_json::Value {
    let mut shown = serde_json::Map::new();
    let mut set = Vec::new();
    for (name, value, redacted) in values {
        if *redacted {
            if !value.is_null() {
                set.push(*name);
            }
        } else {
            shown.insert((*name).to_string(), value.clone());
        }
    }
    serde_json::json!({ "values": shown, "redacted": set })
}

/// The changed columns, old → new (redacted ones only as changed).
fn audit_diff(before: &AuditValues, after: &AuditValues) -> Vec<serde_json::Value> {
    after
        .iter()
        .filter_map(|(name, new, redacted)| {
            let old = before
                .iter()
                .find(|(n, _, _)| n == name)
                .map_or(&serde_json::Value::Null, |(_, v, _)| v);
            if old == new {
                return None;
            }
            Some(if *redacted {
                serde_json::json!({ "field": name, "changed": true })
            } else {
                serde_json::json!({ "field": name, "old": old, "new": new })
            })
        })
        .collect()
}

/// For the code `#[model]` emits: a created row, inside its transaction.
/// Not part of the public API.
///
/// # Errors
///
/// The database error.
#[doc(hidden)]
pub async fn audit_created(
    conn: &mut DbConn,
    table: &str,
    user: &CurrentUser,
    id: i64,
    title: String,
    values: AuditValues,
) -> AppResult<()> {
    let entry =
        audit_entry("create", table, user, id, title, &values).data(audit_snapshot(&values));
    crate::audit::record_in(conn, entry).await
}

/// For the code `#[model]` emits: an updated row, inside its transaction —
/// nothing when no column changed. Not part of the public API.
///
/// # Errors
///
/// The database error.
#[doc(hidden)]
pub async fn audit_updated(
    conn: &mut DbConn,
    table: &str,
    user: &CurrentUser,
    id: i64,
    title: String,
    before: AuditValues,
    after: AuditValues,
) -> AppResult<()> {
    let changes = audit_diff(&before, &after);
    if changes.is_empty() {
        return Ok(());
    }
    let entry = audit_entry("update", table, user, id, title, &after)
        .data(serde_json::json!({ "changes": changes }));
    crate::audit::record_in(conn, entry).await
}

/// For the code `#[model]` emits: a deleted row with all it held, inside
/// its transaction. Not part of the public API.
///
/// # Errors
///
/// The database error.
#[doc(hidden)]
pub async fn audit_deleted(
    conn: &mut DbConn,
    table: &str,
    user: &CurrentUser,
    id: i64,
    title: String,
    values: AuditValues,
) -> AppResult<()> {
    let entry =
        audit_entry("delete", table, user, id, title, &values).data(audit_snapshot(&values));
    crate::audit::record_in(conn, entry).await
}

/// For the code `#[model]` emits: a row action and what it changed (`after`
/// `None`: the action removed the row). Recorded right after the action,
/// which runs on its own. Not part of the public API.
///
/// # Errors
///
/// The database error.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn audit_acted(
    db: &Db,
    table: &str,
    user: &CurrentUser,
    id: i64,
    title: String,
    action: &str,
    before: AuditValues,
    after: Option<AuditValues>,
) -> AppResult<()> {
    let changes = after
        .as_ref()
        .map_or_else(Vec::new, |after| audit_diff(&before, after));
    let entry = audit_entry(
        "action",
        table,
        user,
        id,
        title,
        after.as_ref().unwrap_or(&before),
    )
    .data(serde_json::json!({
        "action": action,
        "changes": changes,
        "removed": after.is_none(),
    }));
    crate::audit::record(db, entry).await
}

/// The [`AppError::Conflict`] message (and form error code) of a delete
/// refused because the row is the last one filing its parent under a scope
/// (`scoped_through`): a parent always keeps at least one.
pub const LAST_SCOPE_ROW: &str = "last_scope_row";

/// Checks what no single `#[model]` expansion can see: that parents,
/// shown relations and link ends name registered models, that nesting is
/// one level deep, and that no two models claim the same URL. Every problem
/// is reported together.
///
/// [`mount_all`] panics on an error (a broken app must not boot);
/// `testing::TestApp` runs it too, so `cargo test` catches it first.
///
/// # Errors
///
/// One line per problem.
// One pass per rule, kept together so every boot problem is listed at once.
#[allow(clippy::too_many_lines)]
pub fn check() -> Result<(), String> {
    let mut problems = Vec::new();
    let models = registered_models();
    // Struct names identify models (foreign keys, relations, parents), so
    // two crates — the app and a module, or two modules — can't share one.
    for (i, a) in models.iter().enumerate() {
        for b in &models[i + 1..] {
            if a.table.struct_name == b.table.struct_name {
                problems.push(format!(
                    "two models are named `{}`: table `{}` from `{}` and table `{}` from `{}` \
                     — rename one of the structs",
                    a.table.struct_name, a.table.name, a.krate, b.table.name, b.krate
                ));
            }
        }
    }
    for m in models {
        let name = &m.table.struct_name;
        check_grants(m, models, &mut problems);
        if let Some(column) = m.ui.parent {
            match m.parent() {
                None => problems.push(format!(
                    "{name}: parent column `{column}` must reference a #[model] struct"
                )),
                Some(parent) if parent.ui.parent.is_some() => problems.push(format!(
                    "{name}: parent `{}` is itself nested — only one level of nesting is \
                     supported",
                    parent.table.struct_name
                )),
                Some(_) => {}
            }
            if m.ui.public_read.is_some() || m.ui.api {
                problems.push(format!(
                    "{name}: a nested model can't be public_read or api — its rows only exist \
                     under a parent"
                ));
            }
        }
        // Children and links share the `{base}/{id}/{segment}` space.
        let mut segments: Vec<&str> = models
            .iter()
            .filter(|c| c.ui.parent.is_some() && c.parent().is_some_and(|p| std::ptr::eq(p, m)))
            .map(ModelMeta::segment)
            .chain(
                registered_links()
                    .iter()
                    .filter(|l| l.ui.owner == *name)
                    .map(LinkMeta::segment),
            )
            .collect();
        segments.sort_unstable();
        for pair in segments.windows(2) {
            if pair[0] == pair[1] {
                problems.push(format!(
                    "{name}: two nested models/links use the segment `{}` — set path = \"...\"",
                    pair[0]
                ));
            }
        }
        if segments
            .iter()
            .any(|s| ["actions", "create", "delete"].contains(s))
        {
            problems.push(format!(
                "{name}: `actions`, `create` and `delete` are reserved segments under a row"
            ));
        }
        for rel in m.ui.relations.iter().filter(|r| r.show) {
            let Some(target) = model_by_struct(rel.target) else {
                problems.push(format!(
                    "{name}.{}: #[ui(show)] needs `{}` to be a #[model] struct (it may be \
                     `disabled`)",
                    rel.field, rel.target
                ));
                continue;
            };
            for deeper in rel.with {
                let ok = target
                    .ui
                    .relations
                    .iter()
                    .find(|r| r.field == *deeper)
                    .is_some_and(|r| model_by_struct(r.target).is_some());
                if !ok {
                    problems.push(format!(
                        "{name}.{}: show({deeper}) — `{}` has no relation `{deeper}` to a \
                         #[model] struct",
                        rel.field, rel.target
                    ));
                }
            }
        }
    }
    for link in registered_links() {
        for end in [link.ui.owner, link.ui.other] {
            if model_by_struct(end).is_none() {
                problems.push(format!(
                    "{}: link end `{end}` must be a #[model] struct",
                    link.table.struct_name
                ));
            }
        }
    }
    // Any two generated routes on the same method + path: the first one
    // registered would silently shadow the other (e.g. an admin `path`
    // equal to the public `/{table}` pages).
    if problems.is_empty() {
        let mut routes: Vec<(String, String)> = route_table()
            .into_iter()
            .map(|r| {
                (
                    format!("{} {}", r.method, r.path),
                    format!("{} {:?}", r.model, r.kind),
                )
            })
            .collect();
        routes.sort();
        for pair in routes.windows(2) {
            if pair[0].0 == pair[1].0 {
                problems.push(format!(
                    "`{}` is generated twice ({} and {}) — give one a different \
                     #[model(path = \"...\")]",
                    pair[0].0, pair[0].1, pair[1].1
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "invalid model setup ({} problem(s)):\n  - {}",
            problems.len(),
            problems.join("\n  - ")
        ))
    }
}

/// The grant options of one model: scope columns name access scopes, the
/// `within` chain ends, and nothing a grant reaches escapes its check.
fn check_grants(m: &'static ModelMeta, models: &'static [ModelMeta], problems: &mut Vec<String>) {
    let name = &m.table.struct_name;
    let is_scope = |t: Option<&'static ModelMeta>| t.is_some_and(|t| t.ui.access_scope.is_some());
    if let Some(column) = m.ui.scoped_by
        && !is_scope(m.target_of(column))
    {
        problems.push(format!(
            "{name}: scoped_by column `{column}` must reference a #[model(access_scope)] struct"
        ));
    }
    if let Some(column) = m.ui.access_scope.and_then(|s| s.within) {
        if !is_scope(m.scope_within()) {
            problems.push(format!(
                "{name}: access_scope(within = {column}) must reference another \
                 #[model(access_scope)] struct"
            ));
        }
        // Follow the chain: it must end, not come back here.
        let mut current = m.scope_within();
        for _ in 0..models.len() {
            match current {
                Some(next) if std::ptr::eq(next, m) => {
                    problems.push(format!(
                        "{name}: access_scope(within = ...) goes round in a circle"
                    ));
                    break;
                }
                Some(next) => current = next.scope_within(),
                None => break,
            }
        }
    }
    if let Some(through) = m.ui.scoped_through {
        match m.scope_child() {
            Some(child)
                if child.parent().is_some_and(|p| std::ptr::eq(p, m))
                    && child.ui.scoped_by.is_some() =>
            {
                if let Some(column) = child.scope_column()
                    && m.table.column(column).is_some()
                {
                    problems.push(format!(
                        "{name}: has a column `{column}` of its own, but the create form of \
                         scoped_through = {} uses that name for the first scope — rename one",
                        child.table.struct_name
                    ));
                }
            }
            _ => problems.push(format!(
                "{name}: scoped_through `{through}` must be a model nested under {name} with \
                 #[model(parent = ..., scoped_by = ...)]"
            )),
        }
    }
    if let Some(parent) = m.parent()
        && parent.grant_scope().is_some()
        && m.ui.permission.is_some()
    {
        problems.push(format!(
            "{name}: a model nested under the access-scoped `{}` shares its permission — \
             drop permission = \"...\" (its rows are reached through the parent row)",
            parent.table.struct_name
        ));
    }
    if m.ui.no_grants
        && let Some(other) = models.iter().find(|o| {
            !o.ui.no_grants && !o.ui.disabled && o.permission_base() == m.permission_base()
        })
    {
        problems.push(format!(
            "{name}: no_grants, but `{}` shares its permission `{}` and can be granted — \
             give one of them its own permission = \"...\"",
            other.table.struct_name,
            m.permission_base()
        ));
    }
}

impl ModelMeta {
    /// The base permission name: `permission = "..."`, else the parent's
    /// (a nested model belongs to its parent's feature), else the table
    /// name. Generated read endpoints require `<base>.read`, everything
    /// that changes data `<base>.write`.
    #[must_use]
    pub fn permission_base(&self) -> &str {
        if let Some(p) = self.ui.permission {
            return p;
        }
        if let Some(parent) = self.parent() {
            return parent.permission_base();
        }
        &self.table.name
    }

    #[must_use]
    pub fn read_permission(&self) -> String {
        format!("{}.read", self.permission_base())
    }

    #[must_use]
    pub fn write_permission(&self) -> String {
        format!("{}.write", self.permission_base())
    }

    /// The model this one is nested under (`parent = fk`).
    #[must_use]
    pub fn parent(&self) -> Option<&'static ModelMeta> {
        let column = self.table.column(self.ui.parent?)?;
        model_by_struct(&column.references.as_ref()?.table)
    }

    /// The access scope grants reach this model's rows through: the
    /// `scoped_by` target, or the model itself for an `access_scope`.
    /// `None`: no scope — a permission held anywhere reaches every row.
    #[must_use]
    pub fn grant_scope(&'static self) -> Option<&'static ModelMeta> {
        if self.ui.access_scope.is_some() {
            return Some(self);
        }
        if let Some(child) = self.scope_child() {
            return child.grant_scope();
        }
        self.target_of(self.ui.scoped_by?)
    }

    /// For `scoped_through = Child`: the nested model whose rows file this
    /// one under its scopes.
    #[must_use]
    pub fn scope_child(&self) -> Option<&'static ModelMeta> {
        model(self.ui.scoped_through?)
    }

    /// For an `access_scope(within = col)`: the scope its rows lie inside.
    #[must_use]
    pub fn scope_within(&self) -> Option<&'static ModelMeta> {
        self.target_of(self.ui.access_scope?.within?)
    }

    /// The scope the model's scope column names — the `scoped_by` target,
    /// or the `within` scope of an access scope. A value stored in that
    /// column must lie inside the user's write reach.
    #[must_use]
    pub fn scope_column_target(&self) -> Option<&'static ModelMeta> {
        match self.ui.scoped_by {
            Some(column) => self.target_of(column),
            None => self.scope_within(),
        }
    }

    /// The scope column (`scoped_by`, or `within` of an access scope).
    #[must_use]
    pub fn scope_column(&self) -> Option<&'static str> {
        self.ui
            .scoped_by
            .or_else(|| self.ui.access_scope.and_then(|s| s.within))
    }

    fn target_of(&self, column: &str) -> Option<&'static ModelMeta> {
        let column = self.table.column(column)?;
        model_by_struct(&column.references.as_ref()?.table)
    }

    /// The join tables whose links this model owns.
    pub fn links(&self) -> impl Iterator<Item = &'static LinkMeta> + '_ {
        registered_links()
            .iter()
            .filter(|l| l.ui.owner == self.table.struct_name)
    }

    /// The URL segment of a nested model (`path` or the table name).
    #[must_use]
    pub fn segment(&self) -> &str {
        self.ui.path.unwrap_or(&self.table.name)
    }

    /// The base URL path of the generated admin UI, with a leading slash.
    /// An explicit `path = "product-manager"` mounts verbatim at
    /// `/product-manager`; the default is `/admin/{table}` so `public_read`
    /// pages can own the bare `/{table}` paths. A nested model has no fixed
    /// base path — see [`base_path_in`](Self::base_path_in).
    #[must_use]
    pub fn base_path(&self) -> String {
        match self.ui.path {
            Some(p) => format!("/{p}"),
            None => format!("/admin/{}", self.table.name),
        }
    }

    /// The route pattern the admin UI mounts at: the base path, or for a
    /// nested model `{parent base}/{parent_id}/{segment}`.
    #[must_use]
    pub fn base_pattern(&self) -> String {
        match self.parent() {
            Some(parent) => format!("{}/{{parent_id}}/{}", parent.base_path(), self.segment()),
            None => self.base_path(),
        }
    }

    /// The concrete base path for links and redirects: [`base_pattern`]
    /// with the parent id filled in.
    ///
    /// [`base_pattern`]: Self::base_pattern
    #[must_use]
    pub fn base_path_in(&self, parent_id: Option<i64>) -> String {
        match (self.parent(), parent_id) {
            (Some(parent), Some(id)) => {
                format!("{}/{id}/{}", parent.base_path(), self.segment())
            }
            _ => self.base_path(),
        }
    }

    /// The template namespace of the admin pages: the base path without its
    /// leading slash (`admin/posts`, `product-manager`), or for a nested model
    /// `{parent namespace}/{segment}` (`event-manager/runs`).
    #[must_use]
    pub fn template_namespace(&self) -> String {
        match self.parent() {
            Some(parent) => format!("{}/{}", parent.template_namespace(), self.segment()),
            None => self.base_path()[1..].to_string(),
        }
    }

    #[must_use]
    pub fn ui_field(&self, name: &str) -> Option<&'static UiField> {
        self.ui.fields.iter().find(|f| f.name == name)
    }

    fn column_of(&self, field: &UiField) -> &ColumnDef {
        self.table
            .column(field.name)
            .expect("UiField names come from the same struct's columns")
    }

    /// Columns of the generated list table. Explicit `#[ui(list)]` flags win;
    /// with none present, every visible scalar column except the primary key
    /// is shown.
    #[must_use]
    pub fn list_columns(&self) -> Vec<&ColumnDef> {
        let explicit: Vec<&ColumnDef> = self
            .ui
            .fields
            .iter()
            .filter(|f| f.list)
            .map(|f| self.column_of(f))
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }
        self.ui
            .fields
            .iter()
            .filter(|f| !f.hidden)
            .map(|f| self.column_of(f))
            .filter(|c| !c.primary_key)
            .collect()
    }

    /// Columns the list search box matches (`#[ui(search)]`).
    #[must_use]
    pub fn search_columns(&self) -> Vec<&ColumnDef> {
        self.ui
            .fields
            .iter()
            .filter(|f| f.search)
            .map(|f| self.column_of(f))
            .collect()
    }

    /// Columns offered as list filters (`#[ui(filter)]`).
    #[must_use]
    pub fn filter_columns(&self) -> Vec<&ColumnDef> {
        self.ui
            .fields
            .iter()
            .filter(|f| f.filter.is_some())
            .map(|f| self.column_of(f))
            .collect()
    }

    /// Every query-string parameter the list filters read, with its column's
    /// filter kind — `{col}` or `{col}_from`/`{col}_to`.
    #[must_use]
    pub fn filter_params(&self) -> Vec<String> {
        self.ui
            .fields
            .iter()
            .filter_map(|f| f.filter.map(|kind| kind.params(f.name)))
            .flatten()
            .collect()
    }

    /// Columns generated create/edit forms expose — the macro-computed
    /// `form_fields` set (visible, editable, no pk, no `default = now`, no
    /// json), which is also exactly what the generated `create`/`update`
    /// code binds.
    ///
    /// # Panics
    ///
    /// Never in practice: `form_fields` is derived from the same struct's
    /// columns by the macro.
    #[must_use]
    pub fn form_columns(&self) -> Vec<&ColumnDef> {
        self.ui
            .form_fields
            .iter()
            .map(|name| {
                self.table
                    .column(name)
                    .expect("form_fields come from the same struct's columns")
            })
            .collect()
    }

    /// The column shown as a row's title (`title_field`, resolved by the
    /// macro).
    ///
    /// # Panics
    ///
    /// Never in practice: the macro resolves `title_field` from the same
    /// struct's columns.
    #[must_use]
    pub fn title_column(&self) -> &ColumnDef {
        self.table
            .column(self.ui.title_field)
            .expect("title_field resolved by the macro")
    }

    /// The relation joining through foreign-key `column`, if any.
    #[must_use]
    pub fn relation_for(&self, column: &str) -> Option<&'static UiRelation> {
        self.ui.relations.iter().find(|r| r.column == column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_groups_put_the_apps_entries_first_then_each_modules() {
        let entry = |table: &str, krate: &str| serde_json::json!({ "table": table, "krate": krate, "href": format!("/{table}") });
        let nav = [
            entry("contacts", "crm"),
            entry("products", "starter"),
            entry("orders", "fse-shop"),
            entry("deals", "crm"),
        ];
        let modules = [
            ("fse-shop".to_string(), "shop".to_string()),
            ("crm".to_string(), "crm".to_string()),
            ("billing".to_string(), "billing".to_string()),
        ];
        let t = serde_json::json!({ "modules": { "crm": { "title": "CRM" } } });
        let groups = nav_groups(Some(&t), &nav, &modules);
        let tables = |g: &serde_json::Value| -> Vec<String> {
            g["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["table"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(groups.len(), 3, "billing has no entries");
        assert!(groups[0]["module"].is_null() && groups[0]["label"].is_null());
        assert_eq!(tables(&groups[0]), ["products"]);
        assert_eq!(
            groups[1]["label"], "Shop",
            "untranslated: the name, readable"
        );
        assert_eq!(tables(&groups[1]), ["orders"]);
        assert_eq!(groups[2]["label"], "CRM");
        assert_eq!(tables(&groups[2]), ["contacts", "deals"]);
    }
    use fse_schema::SqlType;

    fn column(name: &str, ty: SqlType) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            rust_type: String::new(),
            ty,
            nullable: false,
            primary_key: name == "id",
            unique: false,
            json: false,
            is_enum: false,
            index: false,
            default: None,
            references: None,
            check_in: None,
            renamed_from: None,
        }
    }

    static PLAIN_UI: UiModel = UiModel {
        permission: None,
        path: None,
        public_read: None,
        api: false,
        disabled: false,
        no_create: false,
        no_edit: false,
        no_delete: false,
        title_field: "title",
        owner: None,
        parent: None,
        scoped_by: None,
        access_scope: None,
        no_grants: false,
        scoped_through: None,
        audit: true,
        order_by: None,
        per_page: None,
        public_order_by: None,
        nav: Some(UiNav {
            order: None,
            icon: None,
        }),
        public_nav: None,
        actions: &[],
        relations: &[],
        fields: &[],
        form_fields: &[],
    };

    /// A resource that must never be called — meta-resolution tests only.
    struct NoResource;

    impl ModelResource for NoResource {
        fn list<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
            _: &'a ListQuery,
        ) -> BoxFuture<'a, AppResult<ListResult>> {
            unreachable!()
        }
        fn get<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
            _: i64,
        ) -> BoxFuture<'a, AppResult<Option<RowView>>> {
            unreachable!()
        }
        fn get_by_public<'a>(
            &'a self,
            _: &'a Db,
            _: &'a str,
        ) -> BoxFuture<'a, AppResult<Option<serde_json::Value>>> {
            unreachable!()
        }
        fn visible_ids<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
        ) -> BoxFuture<'a, AppResult<Option<Vec<i64>>>> {
            unreachable!()
        }
        fn refs<'a>(
            &'a self,
            _: &'a Db,
            _: &'a [i64],
        ) -> BoxFuture<'a, AppResult<std::collections::HashMap<i64, Ref>>> {
            unreachable!()
        }
        fn can_create<'a>(&'a self, _: &'a Db, _: Access<'a>) -> BoxFuture<'a, AppResult<bool>> {
            unreachable!()
        }
        fn create<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
            _: &'a FormData,
        ) -> BoxFuture<'a, AppResult<Result<i64, FormErrors>>> {
            unreachable!()
        }
        fn update<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
            _: i64,
            _: &'a FormData,
        ) -> BoxFuture<'a, AppResult<Result<(), FormErrors>>> {
            unreachable!()
        }
        fn delete<'a>(&'a self, _: &'a Db, _: Access<'a>, _: i64) -> BoxFuture<'a, AppResult<()>> {
            unreachable!()
        }
        fn act<'a>(
            &'a self,
            _: &'a Db,
            _: Access<'a>,
            _: i64,
            _: &'a str,
            _: &'a FormData,
        ) -> BoxFuture<'a, AppResult<()>> {
            unreachable!()
        }
    }

    fn meta(columns: Vec<ColumnDef>, fields: &'static [UiField]) -> ModelMeta {
        meta_with(columns, fields, &[])
    }

    fn meta_with(
        columns: Vec<ColumnDef>,
        fields: &'static [UiField],
        form_fields: &'static [&'static str],
    ) -> ModelMeta {
        let ui: &'static UiModel = Box::leak(Box::new(UiModel {
            fields,
            form_fields,
            ..PLAIN_UI
        }));
        ModelMeta {
            table: TableDef {
                name: "notes".into(),
                struct_name: "Note".into(),
                columns,
                relations: Vec::new(),
                composite_uniques: Vec::new(),
                composite_indexes: Vec::new(),
            },
            ui,
            resource: &NoResource,
            krate: "app",
        }
    }

    #[test]
    fn conventions_resolve_from_table_name() {
        static FIELDS: [UiField; 2] = [ui_field_const("id"), ui_field_const("title")];
        let m = meta(
            vec![
                column("id", SqlType::Integer),
                column("title", SqlType::Text),
            ],
            &FIELDS,
        );
        assert_eq!(m.permission_base(), "notes");
        assert_eq!(m.read_permission(), "notes.read");
        assert_eq!(m.write_permission(), "notes.write");
        assert_eq!(m.base_path(), "/admin/notes");
        assert_eq!(m.title_column().name, "title");
    }

    #[test]
    fn list_defaults_to_all_visible_non_pk_columns() {
        static FIELDS: [UiField; 3] = [
            ui_field_const("id"),
            ui_field_const("title"),
            UiField {
                hidden: true,
                ..ui_field_const("secret")
            },
        ];
        let m = meta(
            vec![
                column("id", SqlType::Integer),
                column("title", SqlType::Text),
                column("secret", SqlType::Text),
            ],
            &FIELDS,
        );
        let names: Vec<&str> = m.list_columns().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["title"]);
    }

    #[test]
    fn form_columns_map_the_macro_computed_set() {
        static FIELDS: [UiField; 3] = [
            ui_field_const("id"),
            ui_field_const("title"),
            ui_field_const("created_at"),
        ];
        let m = meta_with(
            vec![
                column("id", SqlType::Integer),
                column("title", SqlType::Text),
                column("created_at", SqlType::Timestamp),
            ],
            &FIELDS,
            &["title"],
        );
        let names: Vec<&str> = m.form_columns().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["title"]);
    }

    const fn ui_field_const(name: &'static str) -> UiField {
        UiField {
            name,
            list: false,
            search: false,
            filter: None,
            readonly: false,
            create_only: false,
            hidden: false,
            private: false,
            required: false,
            format: None,
            widget: UiWidget::Text,
            options: None,
        }
    }
}
