//! Grants — permissions that come from data, scoped to rows.
//!
//! Roles (`define_roles!`) are fixed in code and hold their permissions
//! everywhere. Some apps need more: roles their customers define, assigned
//! per company or per site ("purchasing for company P, warehouse only at
//! plant South"). An app gets that by registering a **grants loader**:
//!
//! ```ignore
//! FrameworkApp::new()
//!     .models::<AppRole>()
//!     .grants(|db, user| async move {
//!         let mut grants = Grants::new();
//!         for a in find!(RoleAssignment, &db, user_id == user.id()).await? {
//!             let reach = match a.site_id {
//!                 Some(site) => Reach::at::<Site>(site),
//!                 None => Reach::Everywhere,
//!             };
//!             for p in permissions_of(&db, a.role_id).await? {
//!                 grants.allow(p, reach);
//!             }
//!         }
//!         Ok(grants)
//!     })
//! ```
//!
//! The loader runs at most once per request, for signed-in users whose role
//! is neither an admin nor the no-access role. Nothing is cached across
//! requests, so a revoked assignment stops working on the next request.
//!
//! **What a grant reaches** is declared on the models:
//!
//! - `#[model(access_scope)]` — the rows of this model *are* scopes (a
//!   company). `Reach::at::<Company>(id)` reaches that row.
//! - `#[model(access_scope(within = company_id))]` — scopes inside another
//!   scope (a plant of a company): a grant on the company reaches its
//!   plants too; a grant on one plant reaches only that plant.
//! - `#[model(scoped_by = company_id)]` — rows that belong to one scope (an
//!   invoice of a company). Reads show only rows inside the user's reach for
//!   `<base>.read`; changing a row needs `<base>.write` reaching it; a new or
//!   moved row may only name a scope inside that reach.
//! - `#[model(scoped_through = ItemCompany)]` — rows that belong to one or
//!   more scopes (an item several companies use), through a nested model
//!   `#[model(parent = item_id, scoped_by = company_id)]` holding one row
//!   per scope (the company's part of the item). A row is visible when one
//!   of its scope rows is inside the read reach, changeable when all of
//!   them are inside the write reach; the create form names the first
//!   scope, and the last scope row of a row can't be deleted. Each scope
//!   row is read and changed under its own scope.
//! - Models without any of these (partners) belong to everyone in the
//!   app: a permission held anywhere reaches all of their rows.
//! - `#[model(no_grants)]` — never granted by data (the app's own role and
//!   assignment tables): only roles in code reach them.
//!
//! `users.*`, `admin_settings.*` and `all` are never granted by data either:
//! user administration and the admin settings stay with the roles in code.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use actix_web::{HttpMessage as _, HttpRequest};
use futures::future::BoxFuture;
use serde::Serialize;

use crate::error::AppResult;
use crate::models::{self, CurrentUser, Db, ModelMeta};
use crate::roles::entry_grants;

/// Implemented by `#[model(access_scope)]` for models whose rows are scopes
/// a grant can reach — see [`Reach::at`].
pub trait AccessScope: models::Model {}

/// Implemented by `#[model(parent = .., scoped_by = ..)]`: a nested model
/// whose rows each file the parent row under one scope. The parent names it
/// with `#[model(scoped_through = ...)]`; the code `#[model]` emits for the
/// parent reaches the child's columns through this trait.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't file another model under scopes",
    label = "scoped_through names this model",
    note = "give it #[model(parent = <its parent column>, scoped_by = <its scope column>)]"
)]
pub trait ScopedChild: models::Model + Sized {
    /// The column naming the parent row.
    const PARENT: fse_orm::Col<i64>;
    /// The column naming the scope row.
    const SCOPE: fse_orm::Col<i64>;
    /// Whether a row can be inserted from the parent and the scope alone
    /// (every other column is nullable or has a default) — what creating
    /// the parent with its first scope row needs.
    const INSERTABLE: bool;

    /// The scope this row files its parent under.
    fn scope_id(&self) -> i64;

    /// The row's columns, for the audit log. Not part of the public API.
    #[doc(hidden)]
    fn audit_values(&self) -> models::AuditValues;

    /// The row's title, for the audit log. Not part of the public API.
    #[doc(hidden)]
    fn audit_title(&self) -> String;

    /// Inserts the first scope row of a new parent row, inside the parent's
    /// create transaction. Not part of the public API.
    #[doc(hidden)]
    fn insert_first(
        conn: &mut models::DbConn,
        parent_id: i64,
        scope_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, models::DbResult<Self>>;
}

/// `insert_first` of a scope row model that can't be inserted from the
/// parent and the scope alone. A `scoped_through` parent refuses to compile
/// against such a model, so this only answers a direct call. Not part of
/// the public API.
#[doc(hidden)]
#[must_use]
pub fn not_insertable(table: &str) -> sqlx::Error {
    sqlx::Error::Protocol(format!(
        "`{table}` has NOT NULL columns without a default: a row can't be inserted from its \
         parent and scope alone"
    ))
}

/// Where a grant applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Every row.
    Everywhere,
    /// One row of an access scope (and, through `within`, the scopes inside
    /// it). Build it with [`Reach::at`].
    At { table: &'static str, id: i64 },
}

impl Reach {
    /// Row `id` of the access scope `S`.
    #[must_use]
    pub fn at<S: AccessScope>(id: i64) -> Self {
        Self::At {
            table: <S as models::Model>::TABLE,
            id,
        }
    }
}

/// The permissions a user's data grants, each with where it applies.
///
/// Matching is the same as for roles: an exact name, or `"crm.*"` for every
/// `crm.<something>`. Permissions that data can never grant (see the
/// [module docs](self)) are ignored.
#[derive(Default)]
pub struct Grants {
    entries: Vec<(String, Reach)>,
    /// Per request: the expanded reach per (scope table, permission).
    expanded: Mutex<HashMap<ExpandKey, Expanded>>,
}

/// (scope table, permission).
type ExpandKey = (&'static str, String);

/// An expanded reach: everywhere, or exactly these ids.
#[derive(Clone)]
enum Expanded {
    Everywhere,
    Only(Arc<[i64]>),
}

impl Expanded {
    fn into_ids(self) -> Option<Arc<[i64]>> {
        match self {
            Self::Everywhere => None,
            Self::Only(ids) => Some(ids),
        }
    }

    fn from_ids(ids: Option<&Arc<[i64]>>) -> Self {
        ids.map_or(Self::Everywhere, |ids| Self::Only(ids.clone()))
    }
}

impl std::fmt::Debug for Grants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grants")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl Grants {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grants `permission` (or a `"crm.*"` wildcard) at `reach`.
    pub fn allow(&mut self, permission: impl Into<String>, reach: Reach) -> &mut Self {
        self.entries.push((permission.into(), reach));
        self
    }

    /// Whether `permission` is granted anywhere.
    #[must_use]
    pub fn has(&self, permission: &str) -> bool {
        grantable(permission)
            && self
                .entries
                .iter()
                .any(|(entry, _)| entry_grants(entry, permission))
    }

    /// Whether nothing is granted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn memo(&self, key: &ExpandKey) -> Option<Expanded> {
        self.expanded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn remember(&self, key: ExpandKey, ids: Option<&Arc<[i64]>>) {
        self.expanded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, Expanded::from_ids(ids));
    }
}

/// Permission bases of `#[model(no_grants)]` models.
static NO_GRANTS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    models::registered_models()
        .iter()
        .filter(|m| m.ui.no_grants)
        .map(ModelMeta::permission_base)
        .collect()
});

/// Whether data may grant `permission` at all.
pub(crate) fn grantable(permission: &str) -> bool {
    let under = |base: &str| {
        permission
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('.'))
    };
    !(permission.is_empty()
        || permission == "all"
        || permission == "none"
        || under("users")
        || under("admin_settings")
        || NO_GRANTS.iter().any(|base| under(base)))
}

/// The ids of `scope` (an access-scope model) where `user` holds
/// `permission`: `None` = everywhere, else the sorted ids (empty: nowhere).
///
/// Admins and roles that hold the permission reach everywhere. A grant
/// reaches the scope rows it names, plus — for a scope `within` another —
/// the rows inside the parent scope rows it reaches.
pub(crate) fn allowed<'a>(
    db: &'a Db,
    user: &'a CurrentUser,
    scope: &'static ModelMeta,
    permission: &'a str,
) -> BoxFuture<'a, AppResult<Option<Arc<[i64]>>>> {
    Box::pin(async move {
        if user.is_admin() || user.role_has(permission) {
            return Ok(None);
        }
        let Some(grants) = user.grants() else {
            return Ok(Some(Arc::from([])));
        };
        if !grants.has(permission) {
            return Ok(Some(Arc::from([])));
        }
        let key = (scope.table.name.as_str(), permission.to_string());
        if let Some(hit) = grants.memo(&key) {
            return Ok(hit.into_ids());
        }
        let mut everywhere = false;
        let mut ids = Vec::new();
        for (entry, reach) in &grants.entries {
            if !entry_grants(entry, permission) {
                continue;
            }
            match reach {
                Reach::Everywhere => everywhere = true,
                Reach::At { table, id } if *table == key.0 => ids.push(*id),
                Reach::At { .. } => {}
            }
        }
        let result = if everywhere {
            None
        } else {
            let mut within_everywhere = false;
            if let Some(parent) = scope.scope_within() {
                match allowed(db, user, parent, permission).await? {
                    None => within_everywhere = true,
                    Some(parents) if !parents.is_empty() => {
                        ids.extend(scope.resource.ids_within(db, &parents).await?);
                    }
                    Some(_) => {}
                }
            }
            if within_everywhere {
                None
            } else {
                ids.sort_unstable();
                ids.dedup();
                Some(Arc::from(ids))
            }
        };
        grants.remember(key, result.as_ref());
        Ok(result)
    })
}

/// Whether `ids` (from [`allowed`]) contains `id`.
pub(crate) fn reaches(ids: Option<&Arc<[i64]>>, id: i64) -> bool {
    ids.is_none_or(|ids| ids.binary_search(&id).is_ok())
}

// ---------------------------------------------------------------- loading

type LoadFn = Arc<dyn Fn(Db, CurrentUser) -> BoxFuture<'static, AppResult<Grants>> + Send + Sync>;

/// The app's grants loader, in the app data (`None` without one).
#[derive(Clone, Default)]
pub(crate) struct GrantsLoader(pub(crate) Option<LoadFn>);

impl GrantsLoader {
    pub(crate) fn new<F, Fut>(load: F) -> Self
    where
        F: Fn(Db, CurrentUser) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AppResult<Grants>> + Send + 'static,
    {
        Self(Some(Arc::new(move |db, user| Box::pin(load(db, user)))))
    }
}

/// What a request already loaded, so its extractors and its page share one
/// load.
struct RequestGrants {
    user_id: i64,
    grants: Arc<Grants>,
}

/// The grants of the request's user, loaded once per request. `None`
/// without a loader, on the portal, and for admins (who need none) and the
/// no-access role (who gets none).
pub(crate) async fn for_request(
    req: &HttpRequest,
    user: &CurrentUser,
) -> AppResult<Option<Arc<Grants>>> {
    let Some(load) = req.app_data::<GrantsLoader>().and_then(|l| l.0.clone()) else {
        return Ok(None);
    };
    if user.is_admin()
        || user.is_no_access()
        || matches!(
            crate::tenancy::site(req),
            Some(crate::tenancy::Site::Portal(_))
        )
    {
        return Ok(None);
    }
    if let Some(grants) = cached(req, user.id()) {
        return Ok(Some(grants));
    }
    let db = crate::tenancy::RequestDb::db(req);
    let grants = Arc::new(load(db, user.clone()).await?);
    req.extensions_mut().insert(RequestGrants {
        user_id: user.id(),
        grants: grants.clone(),
    });
    Ok(Some(grants))
}

/// The grants this request already loaded for `user_id`.
pub(crate) fn cached(req: &HttpRequest, user_id: i64) -> Option<Arc<Grants>> {
    req.extensions()
        .get::<RequestGrants>()
        .filter(|memo| memo.user_id == user_id)
        .map(|memo| memo.grants.clone())
}

/// Loads the grants of the request's signed-in user before a page renders,
/// so the (synchronous) sidebar can show what they grant. Only ever adds
/// links: every request checks its own permissions.
pub(crate) async fn preload(req: &HttpRequest) {
    if req
        .app_data::<GrantsLoader>()
        .is_none_or(|loader| loader.0.is_none())
    {
        return;
    }
    let Some(read) = req.app_data::<crate::auth::UserReader>().and_then(|r| r.0) else {
        return;
    };
    let Ok((user, _, _)) = read(req) else {
        return;
    };
    if let Err(err) = for_request(req, &user).await {
        tracing::warn!(error = %err, "loading the grants for the sidebar failed");
    }
}

// ---------------------------------------------------------------- catalog

/// One feature's grantable permissions — a row of a role editor.
#[derive(Debug, Clone, Serialize)]
pub struct PermissionGroup {
    /// The permission base (`invoices`), the prefix of every permission.
    pub base: String,
    /// The table whose locale texts name the group (`models.<table>.title`),
    /// when the group belongs to a model.
    pub table: Option<String>,
    /// The module package the group comes from (`None`: the app's own).
    pub module: Option<String>,
    /// Every permission of the group, `<base>.read` / `<base>.write` first.
    pub permissions: Vec<String>,
    /// The access-scope tables its rows belong to (`legal_entities`); empty
    /// when a permission held anywhere reaches every row.
    pub scopes: Vec<String>,
}

/// Every permission data may grant: each model's `<base>.read` /
/// `<base>.write` (except `disabled` and `no_grants` models), the
/// permissions modules declare (`ModuleDef::permissions`) and the app's own
/// (`FrameworkApp::permissions`). In the app data as `web::Data<Catalog>`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Catalog {
    groups: Vec<PermissionGroup>,
}

impl Catalog {
    pub(crate) fn build(
        modules: &[crate::modules::ModuleDef],
        app_permissions: &[&'static str],
    ) -> Self {
        let module_package = |krate: &str| {
            modules
                .iter()
                .find(|m| m.app_config.map_or(m.name, |(package, _)| package) == krate)
                .map(|m| {
                    m.app_config
                        .map_or(m.name, |(package, _)| package)
                        .to_string()
                })
        };
        let mut groups: Vec<PermissionGroup> = Vec::new();
        // A group is named after the model that owns its permission base —
        // the parent, not a nested model whose table happens to sort first
        // (`item_companies` < `items`) — and lists the scopes of all of its
        // models.
        let grantable_models = models::registered_models()
            .iter()
            .filter(|m| !m.ui.disabled && !m.ui.no_grants);
        let (owners, nested): (Vec<_>, Vec<_>) =
            grantable_models.partition(|m| m.parent().is_none() || m.ui.permission.is_some());
        for m in owners.into_iter().chain(nested) {
            let base = m.permission_base().to_string();
            let scope = m.grant_scope().map(|s| s.table.name.clone());
            if let Some(group) = groups.iter_mut().find(|g| g.base == base) {
                if let Some(scope) = scope
                    && !group.scopes.contains(&scope)
                {
                    group.scopes.push(scope);
                    group.scopes.sort();
                }
                continue;
            }
            groups.push(PermissionGroup {
                permissions: vec![m.read_permission(), m.write_permission()],
                table: Some(m.table.name.clone()),
                module: module_package(m.krate),
                scopes: scope.into_iter().collect(),
                base,
            });
        }
        let declared = modules
            .iter()
            .flat_map(|m| {
                let package = m.app_config.map_or(m.name, |(package, _)| package);
                m.permissions.iter().map(move |p| (*p, Some(package)))
            })
            .chain(app_permissions.iter().map(|p| (*p, None)));
        for (permission, module) in declared {
            if !grantable(permission) {
                continue;
            }
            let base = permission
                .rsplit_once('.')
                .map_or(permission, |(base, _)| base)
                .to_string();
            match groups.iter_mut().find(|g| g.base == base) {
                Some(group) => {
                    if !group.permissions.iter().any(|p| p == permission) {
                        group.permissions.push(permission.to_string());
                    }
                }
                None => groups.push(PermissionGroup {
                    base,
                    table: None,
                    module: module.map(str::to_string),
                    permissions: vec![permission.to_string()],
                    scopes: Vec::new(),
                }),
            }
        }
        Self { groups }
    }

    /// The groups, models first (by table name), then declared permissions.
    #[must_use]
    pub fn groups(&self) -> &[PermissionGroup] {
        &self.groups
    }

    /// Whether data may grant `permission` — exactly one of the listed
    /// names. Check every permission a role editor stores against this.
    #[must_use]
    pub fn contains(&self, permission: &str) -> bool {
        self.groups
            .iter()
            .any(|g| g.permissions.iter().any(|p| p == permission))
    }

    /// Every permission, in group order.
    pub fn permissions(&self) -> impl Iterator<Item = &str> {
        self.groups
            .iter()
            .flat_map(|g| g.permissions.iter().map(String::as_str))
    }
}
