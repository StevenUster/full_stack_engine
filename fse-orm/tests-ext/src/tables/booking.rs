//! A table referencing another crate's struct, with an `include:` relation
//! to it — resolved through .fse/external.json.

use fse_orm::Table;
use tests_app::tables::event::Event;

#[derive(Table, Debug, Clone)]
pub struct Booking {
    pub id: i64,
    #[orm(references(Event, on_delete = cascade))]
    pub event_id: i64,
    #[orm(relation = event_id)]
    pub event: Option<Event>,
    pub seats: i64,
}
