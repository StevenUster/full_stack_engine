//! The snapshot file (`.fse/schema.json`): the schema state the last
//! generated migration brought the database to. Committed to git so
//! migration generation is deterministic and reviewable.

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::model::{Schema, TableDef};

pub const SNAPSHOT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct SnapshotFile {
    version: u32,
    schema: Schema,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained: Vec<TableDef>,
}

/// The whole snapshot file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    /// The schema the generated migrations produce.
    pub schema: Schema,
    /// Tables of removed modules: still in the database (removing a module
    /// never drops its data), no longer in the schema. A diff never drops
    /// them, and when their module comes back they rejoin the schema as they
    /// were, so only the changes since are migrated.
    pub retained: Vec<TableDef>,
}

pub fn schema_to_json(schema: &Schema) -> String {
    snapshot_to_json(&Snapshot {
        schema: schema.clone(),
        retained: Vec::new(),
    })
}

pub fn schema_from_json(json: &str) -> Result<Schema, Error> {
    Ok(snapshot_from_json(json)?.schema)
}

pub fn snapshot_to_json(snapshot: &Snapshot) -> String {
    let mut retained = snapshot.retained.clone();
    retained.sort_by(|a, b| a.name.cmp(&b.name));
    let file = SnapshotFile {
        version: SNAPSHOT_VERSION,
        schema: snapshot.schema.clone(),
        retained,
    };
    let mut json = serde_json::to_string_pretty(&file).expect("schema serializes");
    json.push('\n');
    json
}

pub fn snapshot_from_json(json: &str) -> Result<Snapshot, Error> {
    let file: SnapshotFile = serde_json::from_str(json)
        .map_err(|e| Error::new(format!("invalid schema snapshot: {e}")))?;
    if file.version != SNAPSHOT_VERSION {
        return Err(Error::new(format!(
            "schema snapshot version {} is not supported (expected {SNAPSHOT_VERSION})",
            file.version
        )));
    }
    Ok(Snapshot {
        schema: file.schema,
        retained: file.retained,
    })
}
