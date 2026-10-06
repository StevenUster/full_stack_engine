//! `./app import-contacts contacts.csv` — the reverse of the export: one
//! contact per line (`name, email, company`; a `name` header line is
//! skipped), with the configured delimiter.

use crate::models::contact::Contact;
use crate::{CommandCtx, ContactsConfig, csv, insert};

pub async fn import_contacts(ctx: CommandCtx) -> Result<(), Box<dyn std::error::Error>> {
    let [path] = ctx.args.as_slice() else {
        return Err("usage: import-contacts <file.csv>".into());
    };
    let delimiter = ctx
        .config::<ContactsConfig>()
        .map_or(',', |c| c.csv_delimiter);
    let text = std::fs::read_to_string(path)?;
    let mut imported = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let fields = csv::read_row(line, delimiter);
        let field = |i: usize| {
            fields
                .get(i)
                .map(|f| f.trim().to_string())
                .filter(|f| !f.is_empty())
        };
        let Some(name) = field(0) else { continue };
        if imported == 0 && name.eq_ignore_ascii_case("name") {
            continue;
        }
        insert!(
            Contact,
            ctx.db(),
            name = name,
            email = field(1),
            company = field(2)
        )
        .await?;
        imported += 1;
    }
    println!("imported {imported} contacts");
    Ok(())
}
