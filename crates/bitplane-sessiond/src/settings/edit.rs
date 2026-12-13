//! `settings.set`'s ops on the document, keeping everything they don't touch.

use bitplane_protocol::settings::{FileStatus, SettingValue, SettingsOp};
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use super::file;

/// Where the file has tables; a value there would make it unloadable.
const TABLES: &[&[&str]] = &[
    &["env"],
    &["agent"],
    &["agent", "claude"],
    &["agent", "claude", "env"],
    &["terminal"],
    &["capture"],
];

/// The ops in order, or the index of the first that can't apply and why;
/// `doc` is then partly changed and must be dropped.
pub fn apply(doc: &mut DocumentMut, ops: &[SettingsOp]) -> Result<(), (usize, String)> {
    for (index, op) in ops.iter().enumerate() {
        let result = match op {
            SettingsOp::Set { path, value } => set(doc, path, value),
            SettingsOp::Remove { path } => remove(doc, path),
        };
        result
            .and_then(|()| still_loads(doc))
            .map_err(|reason| (index, reason))?;
    }
    Ok(())
}

pub fn describe(op: &SettingsOp) -> String {
    match op {
        SettingsOp::Set { path, .. } => format!("set {}", path.join(".")),
        SettingsOp::Remove { path } => format!("remove {}", path.join(".")),
    }
}

fn set(doc: &mut DocumentMut, path: &[String], value: &SettingValue) -> Result<(), String> {
    let (key, parents) = path.split_last().ok_or("an empty path")?;
    if TABLES.iter().any(|table| *table == path) {
        return Err(format!(
            "{} is a table; set its keys instead",
            path.join(".")
        ));
    }
    let table = parent_mut(doc.as_table_mut(), false, parents, 0, true)?.expect("created");
    let mut new = match value {
        SettingValue::String(text) => Value::from(text.as_str()),
        SettingValue::Boolean(flag) => Value::from(*flag),
        SettingValue::Integer(int) => Value::from(i64::from(*int)),
    };
    match table.get_mut(key) {
        Some(item) if item.is_table_like() || item.is_array_of_tables() => Err(format!(
            "{} is a table; set its keys instead",
            path.join(".")
        )),
        Some(Item::Value(old)) => {
            *new.decor_mut() = old.decor().clone();
            *old = new;
            Ok(())
        }
        _ => {
            table.insert(key, Item::Value(new));
            Ok(())
        }
    }
}

fn remove(doc: &mut DocumentMut, path: &[String]) -> Result<(), String> {
    let (key, parents) = path.split_last().ok_or("an empty path")?;
    if let Some(table) = parent_mut(doc.as_table_mut(), false, parents, 0, false)? {
        table.remove(key);
    }
    Ok(())
}

/// The table at `path[depth..]` under `table`, created when `create`;
/// `None` when it is missing and not created. A table created inside an
/// inline table is inline too.
fn parent_mut<'a>(
    table: &'a mut dyn TableLike,
    inline: bool,
    path: &[String],
    depth: usize,
    create: bool,
) -> Result<Option<&'a mut dyn TableLike>, String> {
    let Some(key) = path.get(depth) else {
        return Ok(Some(table));
    };
    if table.get(key).is_none() {
        if !create {
            return Ok(None);
        }
        table.insert(key, new_table(inline));
    }
    let item = table.get_mut(key).expect("present");
    let child_inline = item.is_inline_table();
    match item.as_table_like_mut() {
        Some(child) => parent_mut(child, child_inline, path, depth + 1, create),
        None => Err(format!("{} is not a table", path[..=depth].join("."))),
    }
}

fn new_table(inline: bool) -> Item {
    if inline {
        Item::Value(Value::InlineTable(InlineTable::new()))
    } else {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    }
}

/// The text reparses, and at a `version` this daemon reads.
fn still_loads(doc: &DocumentMut) -> Result<(), String> {
    match file::parse(doc.to_string().as_bytes()).status {
        FileStatus::Invalid { message, line, col } => Err(format!(
            "the result is not valid TOML (line {line}, column {col}): {message}"
        )),
        FileStatus::NewerVersion { version } => {
            Err(format!("version {version} is newer than this daemon reads"))
        }
        _ => Ok(()),
    }
}
