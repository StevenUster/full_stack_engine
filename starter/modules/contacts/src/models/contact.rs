//! One contact of the address book: the admin CRUD at `/admin/contacts`,
//! guarded by `contacts.read`/`contacts.write`, with a sidebar entry.

use crate::{chrono::NaiveDateTime, model};

#[model(nav(order = 3, icon = "users"), order_by = "name")]
pub struct Contact {
    pub id: i64,
    #[ui(list, search, max = 120)]
    pub name: String,
    #[ui(list, search, max = 200)]
    pub email: Option<String>,
    #[ui(list, filter, max = 120)]
    pub company: Option<String>,
    #[ui(max = 40)]
    pub phone: Option<String>,
    #[ui(textarea)]
    pub notes: Option<String>,
    #[orm(index, references(User, on_delete = set_null))]
    pub owner_id: Option<i64>,
    #[orm(default = now)]
    #[ui(list, format = date)]
    pub created_at: NaiveDateTime,
}
