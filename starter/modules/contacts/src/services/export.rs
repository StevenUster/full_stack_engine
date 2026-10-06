//! `GET /contacts/export.csv` — every contact as a spreadsheet, for users
//! who may read contacts.

use crate::actix_web::{HttpResponse, get, http::header, web};
use crate::models::contact::Contact;
use crate::{AppData, AppError, AppResult, ContactsConfig, CurrentUser, csv, find};

#[get("/contacts/export.csv")]
pub async fn export_csv(
    data: web::Data<AppData>,
    config: web::Data<ContactsConfig>,
    user: CurrentUser,
) -> AppResult {
    if !user.has_permission("contacts.read") {
        return Err(AppError::NoAuth);
    }
    let contacts = find!(Contact, &data.db, all, order_by: name).await?;
    let delimiter = config.csv_delimiter;
    let mut body = csv::write_row(&["name", "email", "company", "phone"], delimiter);
    for contact in &contacts {
        body.push('\n');
        body.push_str(&csv::write_row(
            &[
                &contact.name,
                contact.email.as_deref().unwrap_or(""),
                contact.company.as_deref().unwrap_or(""),
                contact.phone.as_deref().unwrap_or(""),
            ],
            delimiter,
        ));
    }
    Ok(HttpResponse::Ok()
        .content_type("text/csv; charset=utf-8")
        .insert_header((
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"contacts.csv\"",
        ))
        .body(body))
}
