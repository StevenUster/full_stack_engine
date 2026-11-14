//! Schema diffing: old snapshot + new structs → one migration file.
//!
//! SQLite only supports ADD COLUMN, DROP COLUMN and RENAME COLUMN directly —
//! and even those with restrictions. Anything else (type change, adding
//! NOT NULL/UNIQUE, changing a default, FK or CHECK) is emitted as the
//! standard rebuild dance: create the new shape under a temporary name, copy
//! the rows across, drop the old table, rename.
//!
//! A generated migration must behave the same on a production database as
//! on an empty development one. So the copy never relies on the data being
//! convenient: NULLs bound for a NOT NULL column are filled with the default
//! (or left to a person as a TODO), rows holding an enum value that no
//! longer exists are a TODO, a new UNIQUE over existing rows says how it can
//! fail, and the AUTOINCREMENT counter survives the rebuild.

use crate::error::Error;
use crate::model::{ColumnDef, DefaultValue, Schema, TableDef};
use crate::sql::{
    column_sql, composite_index_name, composite_index_sql, create_table_sql, index_name,
    quote_ident,
};

#[derive(Debug, Clone)]
pub struct Migration {
    /// The full migration file body (plain SQL, sqlx-compatible).
    pub sql: String,
    /// Human-readable one-liner, e.g. `products: add archived_at`.
    pub summary: String,
    /// True when data is lost (dropped tables or columns).
    pub destructive: bool,
    /// True when the generated SQL contains a TODO the user must edit before
    /// applying: a value only a person can choose (a backfill for a new or
    /// newly NOT NULL column without a default, what rows holding a removed
    /// enum value become). Each is an `fse_todo(...)` placeholder, which
    /// makes the unedited migration fail on every database.
    pub needs_manual_edit: bool,
}

impl Migration {
    /// `summary` reduced to a safe migration-file name fragment.
    pub fn filename_slug(&self) -> String {
        let mut slug = String::new();
        for ch in self.summary.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
            } else if !slug.ends_with('_') && !slug.is_empty() {
                slug.push('_');
            }
        }
        let slug = slug.trim_matches('_').to_string();
        slug.chars().take(48).collect()
    }
}

/// Diff two schemas. Returns `None` when they are identical.
pub fn diff_schemas(old: &Schema, new: &Schema) -> Result<Option<Migration>, Error> {
    let mut stmts: Vec<String> = Vec::new();
    let mut summary: Vec<String> = Vec::new();
    let mut destructive = false;
    let mut needs_manual_edit = false;

    for t in &new.tables {
        if old.table(&t.name).is_none() {
            stmts.push(create_table_sql(t));
            stmts.extend(crate::sql::index_sqls(t));
            stmts.extend(crate::sql::composite_index_sqls(t));
            summary.push(format!("create {}", t.name));
        }
    }
    for t in &old.tables {
        if new.table(&t.name).is_none() {
            stmts.push(format!("DROP TABLE {};", quote_ident(&t.name)));
            summary.push(format!("drop {}", t.name));
            destructive = true;
        }
    }
    for t in &new.tables {
        if let Some(old_t) = old.table(&t.name) {
            diff_table(
                old_t,
                t,
                &mut stmts,
                &mut summary,
                &mut destructive,
                &mut needs_manual_edit,
            )?;
        }
    }

    if stmts.is_empty() {
        return Ok(None);
    }
    Ok(Some(Migration {
        sql: stmts.join("\n\n") + "\n",
        summary: summary.join("; "),
        destructive,
        needs_manual_edit,
    }))
}

fn diff_table(
    old: &TableDef,
    new: &TableDef,
    stmts: &mut Vec<String>,
    summary: &mut Vec<String>,
    destructive: &mut bool,
    needs_manual_edit: &mut bool,
) -> Result<(), Error> {
    // Apply pending renames to a copy of the old table so the rest of the
    // diff compares like-for-like. A rename marker whose source column no
    // longer exists (attribute left in place after the migration ran) is
    // ignored.
    let mut eff = old.clone();
    let mut renames: Vec<(String, String)> = Vec::new();
    for c in &new.columns {
        if let Some(from) = &c.renamed_from
            && eff.column(&c.name).is_none()
            && let Some(oc) = eff.columns.iter_mut().find(|oc| oc.name == *from)
        {
            oc.name = c.name.clone();
            renames.push((from.clone(), c.name.clone()));
        }
    }

    let added: Vec<&ColumnDef> = new
        .columns
        .iter()
        .filter(|c| eff.column(&c.name).is_none())
        .collect();
    let dropped: Vec<ColumnDef> = eff
        .columns
        .iter()
        .filter(|c| new.column(&c.name).is_none())
        .cloned()
        .collect();
    let changed: Vec<String> = new
        .columns
        .iter()
        .filter(|c| {
            eff.column(&c.name)
                .is_some_and(|oc| oc.signature() != c.signature())
        })
        .map(|c| c.name.clone())
        .collect();
    // Index toggles on otherwise-unchanged columns: plain CREATE/DROP INDEX.
    let index_changes: Vec<(&ColumnDef, bool)> = new
        .columns
        .iter()
        .filter_map(|c| {
            let old_c = eff.column(&c.name)?;
            (old_c.index != c.index && old_c.signature() == c.signature()).then_some((c, c.index))
        })
        .collect();

    // Composite unique/index changes: also plain CREATE/DROP INDEX, never a
    // rebuild by themselves (same reasoning as single-column `index_changes`).
    let unique_added: Vec<&Vec<String>> = new
        .composite_uniques
        .iter()
        .filter(|c| !old.composite_uniques.contains(c))
        .collect();
    let unique_removed: Vec<&Vec<String>> = old
        .composite_uniques
        .iter()
        .filter(|c| !new.composite_uniques.contains(c))
        .collect();
    let index_added: Vec<&Vec<String>> = new
        .composite_indexes
        .iter()
        .filter(|c| !old.composite_indexes.contains(c))
        .collect();
    let index_removed: Vec<&Vec<String>> = old
        .composite_indexes
        .iter()
        .filter(|c| !new.composite_indexes.contains(c))
        .collect();

    if renames.is_empty()
        && added.is_empty()
        && dropped.is_empty()
        && changed.is_empty()
        && index_changes.is_empty()
        && unique_added.is_empty()
        && unique_removed.is_empty()
        && index_added.is_empty()
        && index_removed.is_empty()
    {
        return Ok(());
    }

    let mut bits: Vec<String> = Vec::new();
    bits.extend(renames.iter().map(|(f, t)| format!("rename {f} -> {t}")));
    bits.extend(added.iter().map(|c| format!("add {}", c.name)));
    bits.extend(dropped.iter().map(|c| format!("drop {}", c.name)));
    bits.extend(changed.iter().map(|c| format!("change {c}")));
    bits.extend(
        index_changes
            .iter()
            .map(|(c, on)| format!("{} {}", if *on { "index" } else { "unindex" }, c.name)),
    );
    bits.extend(
        unique_added
            .iter()
            .map(|c| format!("unique({})", c.join(","))),
    );
    bits.extend(
        unique_removed
            .iter()
            .map(|c| format!("drop unique({})", c.join(","))),
    );
    bits.extend(
        index_added
            .iter()
            .map(|c| format!("index({})", c.join(","))),
    );
    bits.extend(
        index_removed
            .iter()
            .map(|c| format!("drop index({})", c.join(","))),
    );

    let rebuild = !changed.is_empty()
        || added.iter().any(|c| !can_add_column(c))
        || dropped.iter().any(|c| !can_drop_column(c));

    if rebuild {
        // The rebuild drops the old table (and its indexes) and recreates
        // everything, so index changes need no separate statements.
        stmts.push(rebuild_table_sql(old, new, needs_manual_edit));
        stmts.extend(crate::sql::index_sqls(new));
        for cols in &new.composite_uniques {
            let create = composite_index_sql(&new.name, cols, true);
            stmts.push(if unique_added.contains(&cols) {
                format!("{}\n{create}", duplicates_note(&new.name, cols))
            } else {
                create
            });
        }
        for cols in &new.composite_indexes {
            stmts.push(composite_index_sql(&new.name, cols, false));
        }
        summary.push(format!("rebuild {} ({})", new.name, bits.join(", ")));
    } else {
        // A column's name on the other side of this migration's renames.
        let renamed_to = |from: &str| -> String {
            renames
                .iter()
                .find(|(f, _)| f == from)
                .map_or(from, |(_, t)| t.as_str())
                .to_string()
        };
        let renamed_from = |to: &str| -> String {
            renames
                .iter()
                .find(|(_, t)| t == to)
                .map_or(to, |(f, _)| f.as_str())
                .to_string()
        };

        // 1. Indexes that go away (or change name), first: SQLite refuses to
        //    DROP COLUMN a column an index still covers ("error in index ...
        //    after drop column"), and a column removed from the struct takes
        //    its single-column and composite indexes with it.
        for oc in old.columns.iter().filter(|c| c.index) {
            let to = renamed_to(&oc.name);
            let stays = to == oc.name && new.column(&to).is_some_and(|c| c.index);
            if !stays {
                stmts.push(format!(
                    "DROP INDEX IF EXISTS {};",
                    quote_ident(&index_name(&new.name, &oc.name))
                ));
            }
        }
        for cols in unique_removed.iter().chain(&index_removed) {
            stmts.push(format!(
                "DROP INDEX IF EXISTS {};",
                quote_ident(&composite_index_name(&new.name, cols))
            ));
        }
        // 2. Renames (SQLite rewrites the remaining indexes' definitions).
        for (from, to) in &renames {
            stmts.push(format!(
                "ALTER TABLE {} RENAME COLUMN {} TO {};",
                quote_ident(&new.name),
                quote_ident(from),
                quote_ident(to)
            ));
        }
        // 3. Dropped columns, now that nothing indexes them.
        for c in &dropped {
            stmts.push(format!(
                "ALTER TABLE {} DROP COLUMN {};",
                quote_ident(&new.name),
                quote_ident(&c.name)
            ));
        }
        // 4. Added columns.
        for c in &added {
            // The foreign key goes inline: SQLite can't add a table
            // constraint to an existing table.
            let references = c
                .references
                .as_ref()
                .map(|fk| format!(" {}", crate::sql::references_sql(fk)))
                .unwrap_or_default();
            stmts.push(format!(
                "ALTER TABLE {} ADD COLUMN {}{references};",
                quote_ident(&new.name),
                column_sql(c, false)
            ));
        }
        // 5. New indexes, over the final columns.
        for c in new.columns.iter().filter(|c| c.index) {
            let from = renamed_from(&c.name);
            let existed = from == c.name && old.column(&from).is_some_and(|oc| oc.index);
            if !existed {
                stmts.push(create_index_sql(&new.name, &c.name));
            }
        }
        for cols in &unique_added {
            stmts.push(format!(
                "{}\n{}",
                duplicates_note(&new.name, cols),
                composite_index_sql(&new.name, cols, true)
            ));
        }
        for cols in &index_added {
            stmts.push(composite_index_sql(&new.name, cols, false));
        }
        summary.push(format!("{}: {}", new.name, bits.join(", ")));
    }
    if !dropped.is_empty() {
        *destructive = true;
    }
    Ok(())
}

fn create_index_sql(table: &str, column: &str) -> String {
    format!(
        "CREATE INDEX {} ON {} ({});",
        quote_ident(&index_name(table, column)),
        quote_ident(table),
        quote_ident(column)
    )
}

/// SQLite `ALTER TABLE ... ADD COLUMN` restrictions: no PRIMARY KEY or
/// UNIQUE, NOT NULL needs a constant default, `CURRENT_TIMESTAMP` is not
/// allowed as the default, and a REFERENCES clause needs a NULL default.
fn can_add_column(c: &ColumnDef) -> bool {
    let constant_default = matches!(&c.default, Some(d) if !matches!(d, DefaultValue::Now));
    if c.primary_key || c.unique {
        return false;
    }
    if c.references.is_some() {
        return c.nullable && c.default.is_none();
    }
    c.nullable && !matches!(c.default, Some(DefaultValue::Now)) || constant_default
}

/// `ALTER TABLE ... DROP COLUMN` restrictions that only a rebuild gets
/// around: SQLite refuses to drop a PRIMARY KEY or UNIQUE column, or one
/// used in a foreign key. Indexed columns are fine once their indexes are
/// dropped first, which `diff_table` does.
fn can_drop_column(c: &ColumnDef) -> bool {
    !c.primary_key && !c.unique && c.references.is_none()
}

/// A SQL string literal.
fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn sql_text_list<'a>(values: impl IntoIterator<Item = &'a String>) -> String {
    values
        .into_iter()
        .map(|v| sql_text(v))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The value placeholder of a migration that needs a manual edit. A call
/// to a function that doesn't exist fails when the statement is prepared,
/// so an unedited migration fails on *every* database — an empty
/// development one included — instead of passing there and failing on
/// production rows only.
fn todo_placeholder(what: &str) -> String {
    format!("fse_todo({})", sql_text(what))
}

/// Comment above a statement that makes columns UNIQUE over existing rows:
/// it fails (rolling the migration back) when rows already share a value,
/// which an empty development database never shows.
fn duplicates_note(table: &str, cols: &[String]) -> String {
    let list = cols
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let present = cols
        .iter()
        .map(|c| format!("{} IS NOT NULL", quote_ident(c)))
        .collect::<Vec<_>>()
        .join(" AND ");
    format!(
        "-- {table}({}) becomes UNIQUE: this fails, and the migration rolls back,\n\
         -- if existing rows share a value. Find them with\n\
         --   SELECT {list}, COUNT(*) FROM {} WHERE {present} GROUP BY {list} HAVING COUNT(*) > 1;",
        cols.join(", "),
        quote_ident(table),
    )
}

fn rebuild_table_sql(old: &TableDef, new: &TableDef, needs_manual_edit: &mut bool) -> String {
    let table = &new.name;
    let tmp_name = format!("{table}_new");
    let tmp = TableDef {
        name: tmp_name.clone(),
        ..new.clone()
    };
    let create = create_table_sql(&tmp);

    // What a person must decide (a TODO placeholder each) and what they
    // should know (notes), both rendered above the statements.
    let mut todos: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let cols: Vec<String> = new.columns.iter().map(|c| quote_ident(&c.name)).collect();
    let exprs: Vec<String> = new
        .columns
        .iter()
        .map(|c| {
            let source = c
                .renamed_from
                .as_deref()
                .and_then(|from| old.column(from))
                .or_else(|| old.column(&c.name));
            let Some(source) = source else {
                // A new column: its default, NULL, or a backfill.
                if c.unique && c.default.is_some() {
                    notes.push(format!(
                        "-- {table}.{} is new and UNIQUE: every existing row gets its default, so\n\
                         -- the copy below fails once the table holds two rows.",
                        c.name
                    ));
                }
                if let Some(d) = &c.default {
                    return d.sql();
                }
                if c.nullable {
                    return "NULL".into();
                }
                *needs_manual_edit = true;
                todos.push(format!(
                    "{table}.{}: new NOT NULL column without a default; give existing rows a value",
                    c.name
                ));
                return todo_placeholder(&format!("backfill NOT NULL column {}", c.name));
            };

            let mut expr = quote_ident(&source.name);
            // Enum values that disappear: rows still holding one would
            // violate the new CHECK during the copy. Only a person knows
            // what they become, so the copy maps them to a placeholder.
            if let Some(allowed) = c.check_in.as_ref().filter(|v| !v.is_empty()) {
                let lost = match &source.check_in {
                    Some(before) => {
                        let removed: Vec<&String> =
                            before.iter().filter(|v| !allowed.contains(v)).collect();
                        (!removed.is_empty()).then(|| {
                            (
                                format!("IN ({})", sql_text_list(removed.iter().copied())),
                                format!(
                                    "no longer allows {}; map those rows to an allowed value",
                                    sql_text_list(removed.iter().copied())
                                ),
                            )
                        })
                    }
                    // It held arbitrary values before (plain text, another
                    // type, `#[orm(text)]`): anything outside the set.
                    None => Some((
                        format!("NOT IN ({})", sql_text_list(allowed)),
                        format!(
                            "is now limited to {}; map rows holding anything else to one of them",
                            sql_text_list(allowed)
                        ),
                    )),
                };
                if let Some((condition, why)) = lost {
                    *needs_manual_edit = true;
                    todos.push(format!(
                        "{table}.{}: {why} (or leave them out with a WHERE clause)",
                        c.name
                    ));
                    let placeholder =
                        todo_placeholder(&format!("value for {} rows outside the enum", c.name));
                    expr =
                        format!("CASE WHEN {expr} {condition} THEN {placeholder} ELSE {expr} END");
                }
            }
            // Optional → required: NULLs can't be copied into NOT NULL.
            if source.nullable && !c.nullable {
                let fill = match &c.default {
                    Some(d) => d.sql(),
                    None => {
                        *needs_manual_edit = true;
                        todos.push(format!(
                            "{table}.{}: becomes NOT NULL without a default; give rows where it \
                             is NULL a value",
                            c.name
                        ));
                        todo_placeholder(&format!("value for {} where it is NULL", c.name))
                    }
                };
                expr = format!("COALESCE({expr}, {fill})");
            }
            if c.unique && !source.unique {
                notes.push(duplicates_note(table, std::slice::from_ref(&source.name)));
            }
            expr
        })
        .collect();

    let mut header = String::new();
    if !todos.is_empty() {
        header.push_str(
            "-- TODO: this migration needs a manual edit before it can be applied.\n\
             -- Replace every fse_todo(...) placeholder below. Until then it fails on\n\
             -- every database, an empty one included (\"no such function: fse_todo\"),\n\
             -- instead of passing in development and failing on production rows:\n",
        );
        for todo in &todos {
            header.push_str(&format!("--   - {todo}\n"));
        }
    }
    for note in &notes {
        header.push_str(note);
        header.push('\n');
    }
    if !header.is_empty() {
        header.push('\n');
    }

    // Copying explicit ids leaves the new table's AUTOINCREMENT counter at
    // the largest surviving id, so the ids of deleted rows would be handed
    // out again — and a stale link or reference to one would then point at
    // a different row. Carry the old table's counter over before it is
    // dropped (RENAME moves the sqlite_sequence entry along).
    let sequence = if new.auto_id() {
        format!(
            "-- Keep the AUTOINCREMENT counter, so ids of deleted rows are never reused.\n\
             UPDATE sqlite_sequence SET seq = (SELECT MAX(seq) FROM sqlite_sequence WHERE name IN ({lit_table}, {lit_tmp})) WHERE name = {lit_tmp};\n\
             INSERT INTO sqlite_sequence (name, seq) SELECT {lit_tmp}, seq FROM sqlite_sequence WHERE name = {lit_table} AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = {lit_tmp});\n\n",
            lit_table = sql_text(table),
            lit_tmp = sql_text(&tmp_name),
        )
    } else {
        String::new()
    };

    format!(
        "{header}-- {table}: SQLite cannot express this change with ALTER TABLE, so the\n\
         -- table is rebuilt and its rows copied over.\n\
         {create}\n\n\
         INSERT INTO {qtmp} ({})\nSELECT {}\nFROM {qtable};\n\n\
         {sequence}\
         DROP TABLE {qtable};\n\n\
         ALTER TABLE {qtmp} RENAME TO {qtable};",
        cols.join(", "),
        exprs.join(", "),
        qtmp = quote_ident(&tmp_name),
        qtable = quote_ident(table),
    )
}
