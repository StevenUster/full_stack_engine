//! The module's hand-written routes — what the generated
//! `/admin/contacts` doesn't do.

use crate::web;

pub mod directory;
pub mod export;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(directory::directory);
    cfg.service(export::export_csv);
}
