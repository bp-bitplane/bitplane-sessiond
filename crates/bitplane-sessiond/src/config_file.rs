//! A versioned TOML file under the user's config dir, read and written the
//! way the daemon's `settings.toml` is; bitplane-cc uses these for its own.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use bitplane_protocol::settings::FileStatus;
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::env::{self, EnvMap};

/// A TOML file as read once: `doc` is set when it parses.
pub struct TomlFile {
    /// SHA-256 of the bytes, hex; `None` when there are none.
    pub revision: Option<String>,
    pub status: FileStatus,
    pub doc: Option<DocumentMut>,
}

/// A string value with `${NAME}` references, `$$` already a `$`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template(Vec<Piece>);

/// `$XDG_CONFIG_HOME` when absolute, else `$HOME/.config`, else the account
/// database's home `/.config`, all read from `env`.
pub fn config_dir(env: &EnvMap) -> PathBuf {
    env.get("XDG_CONFIG_HOME")
        .filter(|dir| Path::new(dir).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(home).join(".config"))
        })
        .unwrap_or_else(|| env::home_from_passwd().join(".config"))
}

/// `path` read and parsed; a `version` above `newest` is `newerVersion`.
pub fn read(path: &Path, newest: i64) -> TomlFile {
    match std::fs::read(path) {
        Ok(bytes) => parse(&bytes, newest),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => TomlFile {
            revision: None,
            status: FileStatus::Missing,
            doc: None,
        },
        Err(error) => TomlFile {
            revision: None,
            status: FileStatus::Unreadable {
                message: error.to_string(),
            },
            doc: None,
        },
    }
}

/// As [`read`], from the file's bytes; invalid TOML carries the 1-based
/// line and column of the error.
pub fn parse(bytes: &[u8], newest: i64) -> TomlFile {
    let revision = Some(revision(bytes));
    let invalid = |message: String, offset: usize| {
        let (line, col) = line_col(bytes, offset);
        TomlFile {
            revision: revision.clone(),
            status: FileStatus::Invalid { message, line, col },
            doc: None,
        }
    };
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => return invalid("not UTF-8".into(), error.valid_up_to()),
    };
    let doc = match text.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(error) => {
            let offset = error.span().map_or(0, |span| span.start);
            return invalid(error.message().trim().to_string(), offset);
        }
    };
    let status = match newer_version(&doc, newest) {
        Some(version) => FileStatus::NewerVersion { version },
        None => FileStatus::Ok,
    };
    TomlFile {
        revision,
        status,
        doc: Some(doc),
    }
}

pub fn revision(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The document's integer `version`, when it is above `newest`.
pub fn newer_version(doc: &DocumentMut, newest: i64) -> Option<u32> {
    let version = doc.get("version")?.as_integer()?;
    (version > newest).then(|| u32::try_from(version).unwrap_or(u32::MAX))
}

/// A TOML item as JSON, as `settings.get` sends `file.document`; a datetime
/// becomes its text.
pub fn to_json(item: &Item) -> serde_json::Value {
    match item {
        Item::None => serde_json::Value::Null,
        Item::Value(value) => value_json(value),
        Item::Table(table) => table_json(table),
        Item::ArrayOfTables(tables) => tables.iter().map(|table| table_json(table)).collect(),
    }
}

/// A temp file next to `path`, fsynced, then renamed over it, so a crash
/// leaves the old file or the new one. Creates the parent dirs; a new file
/// gets `mode`, an existing one keeps its permissions.
pub fn write_atomically(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&temp)?;
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// A regular file someone may execute, or why not.
pub fn executable(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Err(_) => Err(format!("{} does not exist", path.display())),
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => Ok(()),
        Ok(_) => Err(format!("{} is not an executable file", path.display())),
    }
}

/// `text` with every `${NAME}` looked up, and the names that weren't
/// defined, which expand to `""`; a malformed `${…}` is an error.
pub fn expand(
    text: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(String, Vec<String>), String> {
    let template = Template::parse(text)?;
    let mut undefined = Vec::new();
    let value = template.expand(lookup, &mut undefined);
    Ok((value, undefined))
}

impl Template {
    /// `${NAME}` reads a variable, `$$` is a `$`, any other `$` is itself.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut pieces = Vec::new();
        let mut literal = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            literal.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            if let Some(after) = after.strip_prefix('$') {
                literal.push('$');
                rest = after;
            } else if let Some(after) = after.strip_prefix('{') {
                let Some(end) = after.find('}') else {
                    return Err("unclosed ${".into());
                };
                let name = &after[..end];
                if !is_name(name) {
                    return Err(format!("${{{name}}} is not a variable name"));
                }
                if !literal.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut literal)));
                }
                pieces.push(Piece::Var(name.to_string()));
                rest = &after[end + 1..];
            } else {
                literal.push('$');
                rest = after;
            }
        }
        literal.push_str(rest);
        if !literal.is_empty() {
            pieces.push(Piece::Text(literal));
        }
        Ok(Self(pieces))
    }

    /// Undefined names expand to `""` and are pushed to `undefined`.
    pub fn expand(
        &self,
        lookup: impl Fn(&str) -> Option<String>,
        undefined: &mut Vec<String>,
    ) -> String {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Var(name) => match lookup(name) {
                    Some(value) => out.push_str(&value),
                    None => undefined.push(name.clone()),
                },
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Var(String),
}

fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 1-based line and column (in characters) of byte `offset`.
fn line_col(bytes: &[u8], offset: usize) -> (u32, u32) {
    let before = &bytes[..offset.min(bytes.len())];
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    let col = String::from_utf8_lossy(&before[start..]).chars().count() + 1;
    (line as u32, col as u32)
}

fn table_json(table: &dyn TableLike) -> serde_json::Value {
    serde_json::Value::Object(
        table
            .iter()
            .map(|(key, item)| (key.to_string(), to_json(item)))
            .collect(),
    )
}

fn value_json(value: &Value) -> serde_json::Value {
    match value {
        Value::String(text) => text.value().clone().into(),
        Value::Integer(int) => (*int.value()).into(),
        Value::Float(float) => serde_json::Number::from_f64(*float.value())
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::Boolean(flag) => (*flag.value()).into(),
        Value::Datetime(datetime) => datetime.value().to_string().into(),
        Value::Array(array) => array.iter().map(value_json).collect(),
        Value::InlineTable(table) => table_json(table),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_a(text: &str) -> Result<(String, Vec<String>), String> {
        expand(text, |name| (name == "A").then(|| "a".to_string()))
    }

    #[test]
    fn expands_names_and_keeps_every_other_dollar() {
        assert_eq!(expand_a("x${A}y").unwrap().0, "xay");
        assert_eq!(expand_a("$$A $$${A}").unwrap().0, "$A $a");
        assert_eq!(expand_a("a$b $ end$").unwrap().0, "a$b $ end$");
        assert_eq!(
            expand_a("${NOPE}-${A}").unwrap(),
            ("-a".into(), vec!["NOPE".into()])
        );
    }

    #[test]
    fn a_malformed_reference_is_an_error() {
        assert!(expand_a("${A").is_err());
        assert!(expand_a("${}").is_err());
        assert!(expand_a("${1A}").is_err());
        assert!(expand_a("${A-B}").is_err());
    }
}
