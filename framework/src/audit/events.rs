//! The access events the framework's own flows record — sign-ins, failed
//! and refused ones, sign-outs, account and membership changes. Each call
//! is a no-op in an app without the audit log.

use actix_web::{HttpRequest, web};
use serde_json::{Value, json};

use super::{Entry, active, record};
use crate::error::AppResult;
use crate::tenancy::RequestDb as _;

/// A user's own event (by them, about their row in `users`) in the
/// request's database.
pub(crate) async fn by_user(
    req: &HttpRequest,
    user_id: i64,
    action: &str,
    data: Value,
) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    record(
        &req.db(),
        Entry::access(action)
            .by(user_id)
            .on("users", user_id)
            .data(data),
    )
    .await
}

/// Something `actor` did that is about no one user (an invitation).
pub(crate) async fn done_by(
    req: &HttpRequest,
    actor: i64,
    action: &str,
    data: Value,
) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    record(&req.db(), Entry::access(action).by(actor).data(data)).await
}

/// Something `actor` did to user `target` (an access level changed, a
/// member removed).
pub(crate) async fn about_user(
    req: &HttpRequest,
    actor: i64,
    target: i64,
    action: &str,
    data: Value,
) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    record(
        &req.db(),
        Entry::access(action)
            .by(actor)
            .on("users", target)
            .data(data),
    )
    .await
}

/// A sign-in that failed on the login form: in the request's database —
/// and, with tenancy, in every tenant the account belongs to, so each
/// tenant's admins see attempts on their members' accounts.
pub(crate) async fn login_failed(
    req: &HttpRequest,
    account: Option<i64>,
    email: &str,
    reason: &str,
) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    let data = json!({ "email": email, "reason": reason });
    let mut entry = Entry::access("sign_in_failed").data(data.clone());
    if let Some(account) = account {
        entry = entry.on("users", account);
    }
    record(&req.db(), entry).await?;
    let (Some(account), Some(state)) = (
        account,
        req.app_data::<web::Data<crate::tenancy::TenancyState>>(),
    ) else {
        return Ok(());
    };
    for membership in crate::tenancy::platform::memberships(state.platform(), account).await? {
        let Some(tenant) = state.registry.get(&membership.slug).await? else {
            continue;
        };
        let Some(profile) =
            crate::tenancy::platform::member_profile(state.platform(), tenant.id, account).await?
        else {
            continue;
        };
        record(
            tenant.db(),
            Entry::access("sign_in_failed")
                .on("users", profile)
                .data(json!({ "email": email, "reason": reason, "where": "portal" })),
        )
        .await?;
    }
    Ok(())
}

/// Someone was refused entry to a tenant (recorded in that tenant).
pub(crate) async fn tenant_refused(
    db: &crate::models::Db,
    email: Option<&str>,
    reason: &str,
) -> AppResult<()> {
    if !active() {
        return Ok(());
    }
    record(
        db,
        Entry::access("sign_in_refused").data(json!({ "email": email, "reason": reason })),
    )
    .await
}
