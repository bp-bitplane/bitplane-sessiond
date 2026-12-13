//! Reading `settings.toml`: its revision and status, and what it says,
//! with a warning for each entry that is ignored or falls back.

use std::path::Path;

use bitplane_protocol::settings::{FileStatus, SettingsWarning, WarningKind};
use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::config_file::{self, Template, TomlFile};

/// The newest `version` this daemon reads.
pub const VERSION: i64 = 1;
pub const DEFAULT_TIMEOUT_SECS: u32 = 10;
const TIMEOUT_RANGE: std::ops::RangeInclusive<i64> = 1..=120;

/// What a loadable file says; the defaults for any other.
#[derive(Debug, Clone)]
pub struct FileSettings {
    pub env: Vec<EnvEntry>,
    pub agent_claude_env: Vec<EnvEntry>,
    pub command: Option<Template>,
    pub shell: Option<Template>,
    pub capture_enabled: bool,
    pub timeout_secs: u32,
    pub warnings: Vec<SettingsWarning>,
}

/// One env table entry: `value` is `None` for `NAME = false`.
#[derive(Debug, Clone)]
pub struct EnvEntry {
    pub name: String,
    pub value: Option<Template>,
}

pub fn read(path: &Path) -> TomlFile {
    config_file::read(path, VERSION)
}

pub fn parse(bytes: &[u8]) -> TomlFile {
    config_file::parse(bytes, VERSION)
}

impl Default for FileSettings {
    fn default() -> Self {
        Self {
            env: Vec::new(),
            agent_claude_env: Vec::new(),
            command: None,
            shell: None,
            capture_enabled: true,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            warnings: Vec::new(),
        }
    }
}

impl TomlFile {
    pub(crate) fn settings(&self) -> FileSettings {
        match (&self.status, &self.doc) {
            (FileStatus::Ok, Some(doc)) => FileSettings::from_doc(doc),
            _ => FileSettings::default(),
        }
    }

    /// Why the file is not loaded, as `hello` and `settings.set` say it.
    pub(crate) fn error(&self, path: &Path) -> Option<String> {
        match &self.status {
            FileStatus::Invalid { message, line, col } => Some(format!(
                "{} is not valid TOML (line {line}, column {col}): {message}",
                path.display()
            )),
            FileStatus::Unreadable { message } => {
                Some(format!("can't read {}: {message}", path.display()))
            }
            FileStatus::NewerVersion { version } => Some(format!(
                "written by a newer daemon (version {version}); edit by hand or upgrade"
            )),
            _ => None,
        }
    }
}

impl FileSettings {
    fn from_doc(doc: &DocumentMut) -> Self {
        let mut settings = Self::default();
        let warnings = &mut settings.warnings;
        for (key, item) in doc.iter() {
            match key {
                "version" => {
                    if !item.as_integer().is_some_and(|version| version >= 1) {
                        warnings.push(warning(
                            &["version"],
                            WarningKind::InvalidValue,
                            "version must be a positive integer; read as version 1",
                        ));
                    }
                }
                "env" => {
                    if let Some(table) = table(item, &["env"], warnings) {
                        settings.env = env_table(table, &["env"], warnings);
                    }
                }
                "agent" => {
                    let Some(agent) = table(item, &["agent"], warnings) else {
                        continue;
                    };
                    for (key, item) in agent.iter() {
                        if key != "claude" {
                            warnings.push(unknown(&["agent", key]));
                            continue;
                        }
                        let Some(claude) = table(item, &["agent", "claude"], warnings) else {
                            continue;
                        };
                        for (key, item) in claude.iter() {
                            let path = ["agent", "claude", key];
                            match key {
                                "env" => {
                                    if let Some(table) = table(item, &path, warnings) {
                                        settings.agent_claude_env =
                                            env_table(table, &path, warnings);
                                    }
                                }
                                "command" => settings.command = path_value(item, &path, warnings),
                                _ => warnings.push(unknown(&path)),
                            }
                        }
                    }
                }
                "terminal" => {
                    let Some(terminal) = table(item, &["terminal"], warnings) else {
                        continue;
                    };
                    for (key, item) in terminal.iter() {
                        let path = ["terminal", key];
                        match key {
                            "shell" => settings.shell = path_value(item, &path, warnings),
                            _ => warnings.push(unknown(&path)),
                        }
                    }
                }
                "capture" => {
                    let Some(capture) = table(item, &["capture"], warnings) else {
                        continue;
                    };
                    for (key, item) in capture.iter() {
                        let path = ["capture", key];
                        match key {
                            "enabled" => match item.as_bool() {
                                Some(enabled) => settings.capture_enabled = enabled,
                                None => warnings.push(warning(
                                    &path,
                                    WarningKind::InvalidValue,
                                    "enabled must be true or false; using true",
                                )),
                            },
                            "timeout_secs" => match item.as_integer() {
                                Some(secs) if TIMEOUT_RANGE.contains(&secs) => {
                                    settings.timeout_secs = secs as u32;
                                }
                                _ => warnings.push(warning(
                                    &path,
                                    WarningKind::InvalidValue,
                                    &format!(
                                        "timeout_secs must be an integer from 1 to 120; using {DEFAULT_TIMEOUT_SECS}"
                                    ),
                                )),
                            },
                            _ => warnings.push(unknown(&path)),
                        }
                    }
                }
                _ => warnings.push(unknown(&[key])),
            }
        }
        settings
    }
}

fn table<'a>(
    item: &'a Item,
    path: &[&str],
    warnings: &mut Vec<SettingsWarning>,
) -> Option<&'a dyn TableLike> {
    let table = item.as_table_like();
    if table.is_none() {
        warnings.push(warning(
            path,
            WarningKind::InvalidValue,
            &format!("{} must be a table; ignored", path.join(".")),
        ));
    }
    table
}

fn env_table(
    table: &dyn TableLike,
    path: &[&str],
    warnings: &mut Vec<SettingsWarning>,
) -> Vec<EnvEntry> {
    let mut entries = Vec::new();
    for (name, item) in table.iter() {
        let mut entry_path = path.to_vec();
        entry_path.push(name);
        let mut warn = |kind, message: String| warnings.push(warning(&entry_path, kind, &message));
        if name.is_empty() || name.contains(['=', '\0']) {
            warn(
                WarningKind::InvalidValue,
                format!("{name:?} is not a variable name; ignored"),
            );
            continue;
        }
        if super::is_protected(name) {
            let remedy = match name {
                "SHELL" => "use [terminal] shell",
                _ => "ignored",
            };
            warn(
                WarningKind::ProtectedVariable,
                format!("{name} is set by the daemon; {remedy}"),
            );
            continue;
        }
        let value = match item.as_value() {
            Some(Value::Boolean(flag)) if !*flag.value() => None,
            Some(Value::String(text)) => match Template::parse(text.value()) {
                Ok(template) => Some(template),
                Err(reason) => {
                    warn(WarningKind::BadExpansion, format!("{reason}; ignored"));
                    continue;
                }
            },
            _ => {
                warn(
                    WarningKind::InvalidValue,
                    format!("{name} must be a string, or false to unset it; ignored"),
                );
                continue;
            }
        };
        entries.push(EnvEntry {
            name: name.to_string(),
            value,
        });
    }
    entries
}

/// `command` and `shell`: a string, expanded later.
fn path_value(item: &Item, path: &[&str], warnings: &mut Vec<SettingsWarning>) -> Option<Template> {
    let key = path.last().copied().unwrap_or_default();
    let Some(text) = item.as_str() else {
        warnings.push(warning(
            path,
            WarningKind::InvalidValue,
            &format!("{key} must be a string; ignored"),
        ));
        return None;
    };
    match Template::parse(text) {
        Ok(template) => Some(template),
        Err(reason) => {
            warnings.push(warning(
                path,
                WarningKind::BadExpansion,
                &format!("{reason}; ignored"),
            ));
            None
        }
    }
}

pub fn warning(path: &[&str], kind: WarningKind, message: &str) -> SettingsWarning {
    SettingsWarning {
        path: path.iter().map(|part| part.to_string()).collect(),
        kind,
        message: message.into(),
    }
}

fn unknown(path: &[&str]) -> SettingsWarning {
    warning(
        path,
        WarningKind::UnknownKey,
        &format!("unknown key {}; ignored", path.join(".")),
    )
}
