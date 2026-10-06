//! `GET /contacts` — the address book page (`theme/src/pages/contacts/
//! directory.astro`), and the dashboard widget's count.

use crate::actix_web::{FromRequest, HttpRequest, get, web};
use crate::models::contact::Contact;
use crate::{AppData, AppError, AppResult, CurrentUser, RenderTplExt, count, find, json};

#[get("/contacts")]
pub async fn directory(req: HttpRequest, data: web::Data<AppData>, user: CurrentUser) -> AppResult {
    if !user.has_permission("contacts.read") {
        return Err(AppError::NoAuth);
    }
    let contacts = find!(Contact, &data.db, all, order_by: name).await?;
    let contacts: Vec<_> = contacts
        .iter()
        .map(|c| json!({ "name": c.name, "email": c.email, "company": c.company }))
        .collect();
    Ok(req
        .render_tpl("contacts/directory", &json!({ "contacts": contacts }))
        .await)
}

/// `page_context("index", ...)`: the dashboard widget, for readers only.
pub async fn dashboard_widget(req: HttpRequest) -> AppResult<crate::serde_json::Value> {
    let Ok(user) = CurrentUser::extract(&req).await else {
        return Ok(json!({}));
    };
    if !user.has_permission("contacts.read") {
        return Ok(json!({}));
    }
    let data = req
        .app_data::<web::Data<AppData>>()
        .ok_or_else(|| AppError::Internal("no app data".into()))?;
    let total = count!(Contact, &data.db, all).await?;
    Ok(json!({ "contacts_widget": { "total": total } }))
}
