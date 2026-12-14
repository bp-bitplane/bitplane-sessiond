//! The host's settings file, `bitplane/sessiond/settings.toml` under the
//! config dir: read once at startup to pick the shell, run the login-shell
//! capture and layer the env everything is started with; read and patched
//! again by the root's `settings.get` / `settings.set`.

mod edit;
mod file;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bitplane_protocol::settings::{
    Capture, CaptureStatus, ClaudeCommand, ClaudeCommandSource, NextSettings, Resolved, Settings,
    SettingsFile, SettingsLoaded, SettingsSetParams, SettingsSummary, SettingsWarning, Shell,
    ShellSource, WarningKind,
};
use bitplane_protocol::{ErrorCode, ErrorData, RpcError, method};
use serde_json::Value;

use self::file::{EnvEntry, FileSettings, warning};
use crate::config_file::{self, Template, TomlFile};
use crate::env::{self, EnvMap};
use crate::module::AgentSetup;

/// Variables the daemon sets in sessions itself; a settings entry naming one
/// is ignored, and none is inherited from the login env.
pub const PROTECTED: &[&str] = &[
    "BITPLANE_SESSION_ID",
    "BITPLANE_PLANE_ID",
    "BITPLANE_PLANE_DIR",
    "BITPLANE_HOOK_SOCKET",
    "BITPLANE_HOOK_TOKEN",
    "BITPLANE_HOME_DIR",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "PWD",
    "SHELL",
];

/// Set by a Claude Code session for its children. A shell that inherits them
/// makes the claude started in it a child session, which saves nothing to
/// resume (cc's `PARENT_SESSION_VARS`). User settings such as
/// `CLAUDE_CONFIG_DIR` are deliberately not listed.
pub const PARENT_SESSION_VARS: &[&str] = &[
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
];

pub fn is_protected(name: &str) -> bool {
    PROTECTED.contains(&name) || PARENT_SESSION_VARS.contains(&name)
}

/// The root's `settings.*` methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Set,
}

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            method::SETTINGS_GET => Some(Self::Get),
            method::SETTINGS_SET => Some(Self::Set),
            _ => None,
        }
    }
}

/// The settings this instance started with, and the file as it is now.
pub struct HostSettings {
    path: PathBuf,
    home: String,
    own: EnvMap,
    /// What the capture returned, or the daemon's own env without one.
    base: EnvMap,
    capture: CaptureStatus,
    loaded: SettingsLoaded,
    error: Option<String>,
    effective: Resolved,
    env: Arc<EnvMap>,
    claude: AgentSetup,
    writing: Mutex<()>,
}

/// One resolution of a file against a base env.
struct Resolution {
    resolved: Resolved,
    env: EnvMap,
    claude_env: EnvMap,
    command: Option<Result<PathBuf, String>>,
}

impl HostSettings {
    /// Loads `path`, picks the shell and captures its login env from `own`,
    /// the daemon's own env; `given` stands in for the capture. `home` is
    /// the `BITPLANE_HOME_DIR` everything is started with.
    pub async fn start(path: PathBuf, home: &Path, own: EnvMap, given: Option<EnvMap>) -> Self {
        let home = home.display().to_string();
        let snapshot = file::read(&path);
        let error = snapshot.error(&path);
        if let Some(error) = &error {
            tracing::warn!(%error, "starting without settings");
        }
        let settings = snapshot.settings();
        let mut warnings = settings.warnings.clone();
        let shell = pick_shell(&settings, &own, &mut warnings);
        let (base, capture) = match given {
            Some(env) => (env, CaptureStatus::Ok),
            None if !settings.capture_enabled => (own.clone(), CaptureStatus::Disabled),
            None => {
                let timeout = Duration::from_secs(settings.timeout_secs.into());
                match env::capture(Path::new(&shell.path), &own, timeout).await {
                    Ok(env) => (env, CaptureStatus::Ok),
                    Err(reason) => {
                        tracing::warn!(%reason, "using the daemon's own environment, not the login shell's");
                        (own.clone(), CaptureStatus::Failed(reason))
                    }
                }
            }
        };
        let resolution = resolve(
            &settings,
            &base,
            &home,
            shell,
            capture.clone(),
            &mut warnings,
        );
        Self {
            path,
            home,
            own,
            base,
            capture,
            loaded: SettingsLoaded {
                revision: snapshot.revision,
                status: snapshot.status,
                warnings,
            },
            error,
            effective: resolution.resolved,
            env: Arc::new(resolution.env),
            claude: AgentSetup {
                env: Arc::new(resolution.claude_env),
                command: resolution.command,
            },
            writing: Mutex::new(()),
        }
    }

    /// The capture with `[env]` on top: what modules probe and run with.
    pub fn env(&self) -> Arc<EnvMap> {
        self.env.clone()
    }

    /// What Claude terminals, the registry poll and the availability check use.
    pub fn claude(&self) -> AgentSetup {
        self.claude.clone()
    }

    pub fn summary(&self) -> SettingsSummary {
        SettingsSummary {
            error: self.error.clone(),
            capture_error: match &self.capture {
                CaptureStatus::Failed(reason) => Some(reason.clone()),
                _ => None,
            },
            warnings: self.loaded.warnings.len() as u32,
        }
    }

    /// `settings.get` and `settings.set`.
    pub fn handle(&self, method: Method, params: Option<Value>) -> Result<Value, RpcError> {
        let settings = match method {
            Method::Get => self.get(),
            Method::Set => self.set(crate::module::params(params)?)?,
        };
        Ok(serde_json::to_value(settings).expect("protocol types serialize"))
    }

    pub fn get(&self) -> Settings {
        self.describe(file::read(&self.path))
    }

    /// Applies every op or none, against the `revision` the client read.
    pub fn set(&self, params: SettingsSetParams) -> Result<Settings, RpcError> {
        let _writing = self.writing.lock().unwrap();
        let snapshot = file::read(&self.path);
        if params.revision != snapshot.revision {
            return Err(RpcError::protocol(
                ErrorCode::SettingsChanged,
                format!(
                    "{} changed since it was read; read it again",
                    self.path.display()
                ),
                None,
            ));
        }
        if let Some(error) = snapshot.error(&self.path) {
            return Err(invalid(error, None));
        }
        let mut doc = snapshot
            .doc
            .unwrap_or_else(|| format!("version = {}\n", file::VERSION).parse().unwrap());
        edit::apply(&mut doc, &params.ops).map_err(|(index, reason)| {
            let op = edit::describe(&params.ops[index]);
            invalid(format!("ops[{index}] ({op}): {reason}"), Some(index))
        })?;
        config_file::write_atomically(&self.path, doc.to_string().as_bytes(), 0o666).map_err(
            |error| {
                RpcError::new(
                    RpcError::INTERNAL_ERROR,
                    format!("couldn't write {}: {error}", self.path.display()),
                )
            },
        )?;
        Ok(self.get())
    }

    fn describe(&self, snapshot: TomlFile) -> Settings {
        let settings = snapshot.settings();
        let mut warnings = settings.warnings.clone();
        let shell = pick_shell(&settings, &self.own, &mut warnings);
        let (base, capture) = match settings.capture_enabled {
            true => (&self.base, self.capture.clone()),
            false => (&self.own, CaptureStatus::Disabled),
        };
        let next = resolve(&settings, base, &self.home, shell, capture, &mut warnings);
        Settings {
            path: self.path.display().to_string(),
            pending_restart: snapshot.revision != self.loaded.revision,
            revision: snapshot.revision,
            file: SettingsFile {
                status: snapshot.status,
                document: snapshot
                    .doc
                    .as_ref()
                    .map(|doc| config_file::to_json(doc.as_item())),
            },
            loaded: self.loaded.clone(),
            effective: self.effective.clone(),
            next: NextSettings {
                resolved: next.resolved,
                warnings,
            },
        }
    }
}

/// `[terminal] shell`, expanded against the daemon's own env, else `$SHELL`,
/// the account database, then `/bin/sh`.
fn pick_shell(settings: &FileSettings, own: &EnvMap, warnings: &mut Vec<SettingsWarning>) -> Shell {
    let fallback = || Shell {
        path: env::resolve_shell(own.get("SHELL").map(String::as_str))
            .display()
            .to_string(),
        source: ShellSource::Fallback,
    };
    let Some(template) = &settings.shell else {
        return fallback();
    };
    let path = ["terminal", "shell"];
    let shell = expand(template, own, &path, warnings);
    let problem = if Path::new(&shell).is_absolute() {
        config_file::executable(Path::new(&shell)).err()
    } else {
        Some(format!("{shell:?} is not an absolute path"))
    };
    match problem {
        None => Shell {
            path: shell,
            source: ShellSource::Setting,
        },
        Some(problem) => {
            let fallback = fallback();
            warnings.push(warning(
                &path,
                WarningKind::BadShell,
                &format!("{problem}; using {}", fallback.path),
            ));
            fallback
        }
    }
}

/// `[env]` over `base`, `[agent.claude.env]` over that, and `claude`.
fn resolve(
    settings: &FileSettings,
    base: &EnvMap,
    home: &str,
    shell: Shell,
    status: CaptureStatus,
    warnings: &mut Vec<SettingsWarning>,
) -> Resolution {
    let mut base = base.clone();
    base.insert("SHELL".into(), shell.path.clone());
    base.insert("BITPLANE_HOME_DIR".into(), home.into());
    let (env_vars, env) = layer(&base, &settings.env, &["env"], warnings);
    let (claude_vars, claude_env) = layer(
        &env,
        &settings.agent_claude_env,
        &["agent", "claude", "env"],
        warnings,
    );
    let path = ["agent", "claude", "command"];
    let expanded = settings
        .command
        .as_ref()
        .map(|template| expand(template, &env, &path, warnings));
    let command = expanded.as_ref().and_then(|command| {
        if !Path::new(command).is_absolute() {
            warnings.push(warning(
                &path,
                WarningKind::BadCommand,
                &format!("{command:?} is not an absolute path; using the first claude on PATH"),
            ));
            return None;
        }
        Some(match config_file::executable(Path::new(command)) {
            Ok(()) => Ok(PathBuf::from(command)),
            Err(problem) => {
                warnings.push(warning(&path, WarningKind::BadCommand, &problem));
                Err(format!("[agent.claude] command: {problem}"))
            }
        })
    });
    let claude_command = match &command {
        Some(Ok(path)) => ClaudeCommand {
            path: Some(path.display().to_string()),
            source: ClaudeCommandSource::Setting,
        },
        Some(Err(_)) => ClaudeCommand {
            path: expanded,
            source: ClaudeCommandSource::Setting,
        },
        None => ClaudeCommand {
            path: crate::agent::claude::find(
                claude_env
                    .get("PATH")
                    .map(String::as_str)
                    .unwrap_or_default()
                    .as_ref(),
            )
            .map(|path| path.display().to_string()),
            source: ClaudeCommandSource::Path,
        },
    };
    Resolution {
        resolved: Resolved {
            env: env_vars,
            agent_claude_env: claude_vars,
            claude_command,
            shell,
            capture: Capture {
                enabled: settings.capture_enabled,
                timeout_secs: settings.timeout_secs,
                status,
            },
        },
        env,
        claude_env,
        command,
    }
}

/// Every entry expanded against `below`, never against each other.
fn layer(
    below: &EnvMap,
    entries: &[EnvEntry],
    table: &[&str],
    warnings: &mut Vec<SettingsWarning>,
) -> (BTreeMap<String, Option<String>>, EnvMap) {
    let mut named = BTreeMap::new();
    let mut env = below.clone();
    for entry in entries {
        let mut path = table.to_vec();
        path.push(&entry.name);
        let value = entry
            .value
            .as_ref()
            .map(|template| expand(template, below, &path, warnings));
        match &value {
            Some(value) => env.insert(entry.name.clone(), value.clone()),
            None => env.remove(&entry.name),
        };
        named.insert(entry.name.clone(), value);
    }
    (named, env)
}

fn expand(
    template: &Template,
    env: &EnvMap,
    path: &[&str],
    warnings: &mut Vec<SettingsWarning>,
) -> String {
    let mut undefined = Vec::new();
    let value = template.expand(|name| env.get(name).cloned(), &mut undefined);
    for name in undefined {
        warnings.push(warning(
            path,
            WarningKind::UndefinedVariable,
            &format!("${{{name}}} is not defined; it expands to an empty string"),
        ));
    }
    value
}

fn invalid(message: String, op: Option<usize>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message,
        data: Some(ErrorData {
            code: ErrorCode::SettingsInvalid,
            detail: op.map(|op| serde_json::json!({ "op": op })),
        }),
    }
}
