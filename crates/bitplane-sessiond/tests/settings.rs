//! The host's `settings.toml` against `bitplane-sessiond serve`: what a
//! daemon started with it reports, the env its sessions and tools see, and
//! `settings.get` / `settings.set` on the file.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bitplane_protocol::{ErrorCode, HelloResult, RpcError};
use bitplane_sessiond::client::{Client, ClientError};
use bitplane_sessiond::env::EnvMap;
use serde_json::{Value, json};
use support::{Daemon, Host, Screen, open, shell_env};

/// The login shell: as `-l -i -c <script>` it is the capture, which sets
/// `FROM_PROFILE` and logs who ran it, fails while `$HOME/capture-fails`
/// exists, hangs while `$HOME/capture-hangs` does and exports the `SHELL`
/// named in `$HOME/profile-shell`. Otherwise it is a
/// regular terminal's shell, a plain `/bin/sh` that knows who started it.
const LOGIN_SHELL: &str = r#"#!/bin/sh
if [ "$1 $2 $3" = "-l -i -c" ]; then
  [ -f "$HOME/capture-fails" ] && exit 3
  [ -f "$HOME/capture-hangs" ] && exec sleep 30
  [ -f "$HOME/profile-shell" ] && export SHELL="$(cat "$HOME/profile-shell")"
  echo "$0" >> "$HOME/captured-by"
  export FROM_PROFILE=profile A=login BITPLANE_PLANES_DIR=/from/login BITPLANE_HOOK_TOKEN=leaked
  eval "$4"
  exit
fi
export RAN_BY="$0"
exec /bin/sh
"#;

/// Writes its env to `$HOME/claude-env-<session>`, and as the registry
/// poll's `claude agents --json` to `$HOME/poll-env`.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = agents ]; then env > "$HOME/poll-env"; echo '[]'; exit 0; fi
env > "$HOME/claude-env-$BITPLANE_SESSION_ID"
echo claude-ready
exec cat
"#;

/// Writes the env it is probed with to `$HOME/bp-env`.
const FAKE_BP: &str = "#!/bin/sh\nenv > \"$HOME/bp-env\"\nexit 1\n";

struct Fixture {
    host: Host,
    home: PathBuf,
    bin: PathBuf,
    env: EnvMap,
}

impl Fixture {
    fn new() -> Self {
        let host = Host::new();
        let home = host.home.path().canonicalize().unwrap();
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        executable(&bin.join("login-sh"), LOGIN_SHELL);
        executable(&bin.join("other-sh"), LOGIN_SHELL);
        let mut env = shell_env(&home);
        env.insert("SHELL".into(), bin.join("login-sh").display().to_string());
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        env.insert(
            "XDG_CONFIG_HOME".into(),
            home.join("config").display().to_string(),
        );
        Self {
            host,
            home,
            bin,
            env,
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.home.join("config/bitplane/sessiond/settings.toml")
    }

    fn write(&self, text: &str) {
        let path = self.settings_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.settings_path()).unwrap()
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.home.join(name), "").unwrap();
    }

    fn install_claude(&self, dir: &str) -> PathBuf {
        let dir = self.home.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        executable(&dir.join("claude"), FAKE_CLAUDE);
        dir.join("claude")
    }

    async fn start(&self) -> (Daemon, Client, HelloResult) {
        let mut daemon = self.host.serve_with(&self.env);
        let client = daemon.connect().await;
        let hello = client.hello("test").await.unwrap();
        (daemon, client, hello)
    }

    fn read_env(&self, name: &str) -> EnvMap {
        parse_env(&std::fs::read_to_string(self.home.join(name)).unwrap())
    }

    /// The env a regular terminal opened with `params` runs with.
    async fn terminal_env(&self, client: &mut Client, params: Value) -> EnvMap {
        let session = open(client, params).await;
        let id = session["id"].as_str().unwrap().to_string();
        let mut screen = Screen::attach(client, &id).await;
        screen.type_text(
            client,
            "env > \"$HOME/term-env-$BITPLANE_SESSION_ID\"; echo wr''ote\r",
        );
        screen.wait_for(client, "wrote").await;
        self.read_env(&format!("term-env-{id}"))
    }

    /// The env a Claude terminal's `claude` started with.
    async fn claude_env(&self, client: &Client, params: Value) -> EnvMap {
        let session = open(client, params).await;
        assert_eq!(session["status"]["state"], "running", "{session}");
        let file = format!("claude-env-{}", session["id"].as_str().unwrap());
        self.wait_for_file(&file).await;
        self.read_env(&file)
    }

    async fn wait_for_file(&self, name: &str) {
        let path = self.home.join(name);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < deadline, "no {name}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Written by a shell redirect; give it a moment to finish.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn without_a_file_the_daemon_runs_on_its_login_env() {
    let fixture = Fixture::new();
    let claude = fixture.install_claude("bin");
    let (_daemon, mut client, hello) = fixture.start().await;

    assert_eq!(json!(hello.settings), json!({ "warnings": 0 }));
    let settings = client.call("settings.get", None).await.unwrap();
    let shell = fixture.bin.join("login-sh").display().to_string();
    let resolved = json!({
        "env": {},
        "agentClaudeEnv": {},
        "claudeCommand": { "path": claude.display().to_string(), "source": "path" },
        "shell": { "path": shell, "source": "fallback" },
        "capture": { "enabled": true, "timeoutSecs": 10, "status": "ok" },
    });
    let mut next = resolved.clone();
    next["warnings"] = json!([]);
    assert_eq!(
        settings,
        json!({
            "path": fixture.settings_path().display().to_string(),
            "revision": null,
            "file": { "status": "missing", "document": null },
            "loaded": { "revision": null, "status": "missing", "warnings": [] },
            "pendingRestart": false,
            "effective": resolved,
            "next": next,
        })
    );
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["FROM_PROFILE"], "profile");
}

#[tokio::test]
async fn env_entries_read_the_layer_below_and_unset_with_false() {
    let fixture = Fixture::new();
    fixture.write(
        r#"version = 1
[env]
A = "${A}-env"
B = "${A}"
C = "x${NOPE}y"
D = "a$$b $c $"
E = "${BAD"
FROM_PROFILE = false
G = "false"
N = 5
"#,
    );
    let (_daemon, mut client, hello) = fixture.start().await;

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["A"], "login-env");
    assert_eq!(env["B"], "login");
    assert_eq!(env["C"], "xy");
    assert_eq!(env["D"], "a$b $c $");
    assert!(!env.contains_key("E"));
    assert!(!env.contains_key("FROM_PROFILE"));
    assert_eq!(env["G"], "false");
    assert!(!env.contains_key("N"));

    let settings = client.call("settings.get", None).await.unwrap();
    let mut warnings = kinds(&settings["loaded"]["warnings"]);
    warnings.sort();
    assert_eq!(
        warnings,
        [
            ("env.C", "undefinedVariable"),
            ("env.E", "badExpansion"),
            ("env.N", "invalidValue"),
        ]
        .map(|(path, kind)| (path.to_string(), kind.to_string()))
    );
    let mut sorted = kinds(&settings["next"]["warnings"]);
    sorted.sort();
    assert_eq!(sorted, warnings);
    assert_eq!(hello.settings.warnings, 3);
    assert_eq!(
        settings["effective"]["env"],
        json!({
            "A": "login-env", "B": "login", "C": "xy", "D": "a$b $c $",
            "FROM_PROFILE": null, "G": "false",
        })
    );
}

#[tokio::test]
async fn daemon_variables_are_protected_and_bp_config_variables_pass_through() {
    let fixture = Fixture::new();
    fixture.write(
        r#"[env]
BITPLANE_SESSION_ID = "mine"
TERM = "dumb"
CLAUDECODE = "1"
BITPLANE_DIR = "/settings/bp"
"#,
    );
    let (_daemon, mut client, _hello) = fixture.start().await;

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;

    assert_ne!(env["BITPLANE_SESSION_ID"], "mine");
    assert_eq!(env["TERM"], "xterm-256color");
    assert!(!env.contains_key("CLAUDECODE"));
    assert!(
        !env.contains_key("BITPLANE_HOOK_TOKEN"),
        "not from the login env"
    );
    assert_eq!(env["BITPLANE_DIR"], "/settings/bp");
    assert_eq!(env["BITPLANE_PLANES_DIR"], "/from/login");
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        kinds(&settings["loaded"]["warnings"]),
        ["env.BITPLANE_SESSION_ID", "env.TERM", "env.CLAUDECODE"]
            .map(|path| (path.to_string(), "protectedVariable".to_string()))
    );
}

#[tokio::test]
async fn claude_terminals_get_their_own_table_and_the_client_env_wins() {
    let fixture = Fixture::new();
    let claude = fixture.install_claude("agentbin");
    fixture.write(
        r#"[env]
SHARED = "s"
[agent.claude.env]
PATH = "${HOME}/agentbin:${PATH}"
CLAUDE_ONLY = "${SHARED}-c"
SHARED = false
"#,
    );
    let (_daemon, mut client, _hello) = fixture.start().await;

    let env = fixture
        .claude_env(
            &client,
            json!({ "root": fixture.home, "agent": { "kind": "claude" } }),
        )
        .await;
    assert_eq!(env["CLAUDE_ONLY"], "s-c");
    assert!(!env.contains_key("SHARED"));
    assert!(env["PATH"].starts_with(&format!("{}/agentbin:", fixture.home.display())));
    assert_eq!(env["FROM_PROFILE"], "profile");
    let env = fixture
        .claude_env(
            &client,
            json!({
                "root": fixture.home,
                "agent": { "kind": "claude" },
                "env": { "CLAUDE_ONLY": "client", "SHARED": "client" },
            }),
        )
        .await;
    assert_eq!(env["CLAUDE_ONLY"], "client");
    assert_eq!(env["SHARED"], "client");

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert!(!env.contains_key("CLAUDE_ONLY"));
    assert_eq!(env["SHARED"], "s");

    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["claudeCommand"],
        json!({ "path": claude.display().to_string(), "source": "path" })
    );
    // The registry is read once the launched claude sent no hook for a while.
    fixture.wait_for_file("poll-env").await;
    assert_eq!(fixture.read_env("poll-env")["CLAUDE_ONLY"], "s-c");
}

#[tokio::test]
async fn env_reaches_the_tools_the_daemon_runs() {
    let fixture = Fixture::new();
    executable(&fixture.home.join("tools/bp"), FAKE_BP);
    fixture.write("[env]\nPATH = \"${HOME}/tools:${PATH}\"\nFOR_BP = \"yes\"\n");

    let (_daemon, _client, hello) = fixture.start().await;

    let plane = hello
        .capabilities
        .iter()
        .find(|capability| capability.module == "plane")
        .unwrap();
    assert!(!plane.available, "the fake bp fails its probe");
    assert_eq!(fixture.read_env("bp-env")["FOR_BP"], "yes");
}

#[tokio::test]
async fn command_names_the_claude_binary() {
    let fixture = Fixture::new();
    fixture.install_claude("bin");
    let chosen = fixture.install_claude("tools");
    fixture.write("[agent.claude]\ncommand = \"${HOME}/tools/claude\"\n");
    let (_daemon, client, _hello) = fixture.start().await;

    fixture
        .claude_env(
            &client,
            json!({ "root": fixture.home, "agent": { "kind": "claude" } }),
        )
        .await;
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["claudeCommand"],
        json!({ "path": chosen.display().to_string(), "source": "setting" })
    );
    assert_eq!(settings["loaded"]["warnings"], json!([]));
}

#[tokio::test]
async fn a_relative_command_warns_and_falls_back_to_path() {
    let fixture = Fixture::new();
    let found = fixture.install_claude("bin");
    fixture.write("[agent.claude]\ncommand = \"claude\"\n");
    let (_daemon, client, _hello) = fixture.start().await;

    let settings = client.call("settings.get", None).await.unwrap();

    assert_eq!(
        settings["effective"]["claudeCommand"],
        json!({ "path": found.display().to_string(), "source": "path" })
    );
    assert_eq!(
        kinds(&settings["loaded"]["warnings"]),
        [("agent.claude.command".to_string(), "badCommand".to_string())]
    );
}

#[tokio::test]
async fn a_missing_command_makes_claude_unavailable_with_its_path() {
    let fixture = Fixture::new();
    fixture.install_claude("bin");
    fixture.write("[agent.claude]\ncommand = \"/nonexistent/claude\"\n");
    let (_daemon, client, _hello) = fixture.start().await;

    let listed = client.call("agent.list", None).await.unwrap();
    assert_eq!(listed["kinds"][0]["available"], false);
    let error = listed["kinds"][0]["error"].as_str().unwrap();
    assert!(error.contains("/nonexistent/claude"), "{error}");
    let session = open(
        &client,
        json!({ "root": fixture.home, "agent": { "kind": "claude" } }),
    )
    .await;
    assert_eq!(session["status"]["state"], "spawnFailed");
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["claudeCommand"],
        json!({ "path": "/nonexistent/claude", "source": "setting" })
    );
}

#[tokio::test]
async fn the_shell_setting_runs_the_capture_and_regular_terminals() {
    let fixture = Fixture::new();
    fixture.write("[terminal]\nshell = \"${HOME}/bin/other-sh\"\n");
    let (_daemon, mut client, _hello) = fixture.start().await;
    let other = fixture.bin.join("other-sh").display().to_string();

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;

    assert_eq!(env["RAN_BY"], other);
    assert_eq!(env["SHELL"], other);
    let captured = std::fs::read_to_string(fixture.home.join("captured-by")).unwrap();
    assert_eq!(captured.trim(), other);
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["shell"],
        json!({ "path": other, "source": "setting" })
    );
}

#[tokio::test]
async fn shell_is_the_daemons_and_set_only_by_the_shell_setting() {
    let fixture = Fixture::new();
    fixture.install_claude("bin");
    fixture.write(
        r#"[terminal]
shell = "${HOME}/bin/other-sh"
[env]
SHELL = "/bin/sh"
[agent.claude.env]
SHELL = "/bin/sh"
"#,
    );
    let (mut daemon, mut client, _hello) = fixture.start().await;
    let other = fixture.bin.join("other-sh").display().to_string();
    let login = fixture.bin.join("login-sh").display().to_string();

    let env = fixture
        .claude_env(
            &client,
            json!({ "root": fixture.home, "agent": { "kind": "claude" } }),
        )
        .await;
    assert_eq!(env["SHELL"], other);
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["RAN_BY"], other);
    assert_eq!(env["SHELL"], other);
    let mut second = daemon.connect().await;
    second.hello("test").await.unwrap();
    let env = fixture
        .terminal_env(
            &mut second,
            json!({ "root": fixture.home, "env": { "SHELL": login } }),
        )
        .await;
    assert_eq!(env["RAN_BY"], login, "the client's SHELL wins");
    assert_eq!(env["SHELL"], login);

    let settings = client.call("settings.get", None).await.unwrap();
    let warnings = settings["loaded"]["warnings"].as_array().unwrap();
    assert_eq!(
        kinds(&settings["loaded"]["warnings"]),
        ["env.SHELL", "agent.claude.env.SHELL"]
            .map(|path| (path.to_string(), "protectedVariable".to_string()))
    );
    assert_eq!(
        warnings[0]["message"],
        "SHELL is set by the daemon; use [terminal] shell"
    );
    assert_eq!(settings["effective"]["env"], json!({}));
}

#[tokio::test]
async fn terminals_run_the_reported_shell_whatever_the_profile_exports() {
    let fixture = Fixture::new();
    let other = fixture.bin.join("other-sh").display().to_string();
    std::fs::write(fixture.home.join("profile-shell"), &other).unwrap();
    let (_daemon, mut client, _hello) = fixture.start().await;
    let login = fixture.bin.join("login-sh").display().to_string();

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;

    assert_eq!(env["RAN_BY"], login);
    assert_eq!(env["SHELL"], login);
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["shell"],
        json!({ "path": login, "source": "fallback" })
    );
}

#[tokio::test]
async fn an_unusable_shell_warns_and_falls_back() {
    let fixture = Fixture::new();
    fixture.write("[terminal]\nshell = \"other-sh\"\n");
    let (_daemon, mut client, _hello) = fixture.start().await;
    let login = fixture.bin.join("login-sh").display().to_string();

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;

    assert_eq!(env["RAN_BY"], login);
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["shell"],
        json!({ "path": login, "source": "fallback" })
    );
    assert_eq!(
        kinds(&settings["loaded"]["warnings"]),
        [("terminal.shell".to_string(), "badShell".to_string())]
    );
}

#[tokio::test]
async fn capture_can_be_turned_off() {
    let fixture = Fixture::new();
    fixture.write("[capture]\nenabled = false\n[env]\nOWN = \"${SHELL}\"\n");
    let (_daemon, mut client, hello) = fixture.start().await;

    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;

    assert!(!env.contains_key("FROM_PROFILE"));
    assert_eq!(env["OWN"], fixture.env["SHELL"]);
    assert!(!fixture.home.join("captured-by").exists());
    assert_eq!(hello.settings.capture_error, None);
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["capture"],
        json!({ "enabled": false, "timeoutSecs": 10, "status": "disabled" })
    );
}

#[tokio::test]
async fn a_failed_capture_is_reported_and_sessions_use_the_daemons_env() {
    let fixture = Fixture::new();
    fixture.touch("capture-fails");
    let (_daemon, mut client, hello) = fixture.start().await;

    let error = hello.settings.capture_error.unwrap();
    assert!(error.contains("login-sh"), "{error}");
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["effective"]["capture"]["status"],
        json!({ "failed": error })
    );
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert!(!env.contains_key("FROM_PROFILE"));
}

#[tokio::test]
async fn a_capture_that_hangs_times_out_after_timeout_secs() {
    let fixture = Fixture::new();
    fixture.touch("capture-hangs");
    fixture.write("[capture]\ntimeout_secs = 1\n");
    let started = Instant::now();

    let (_daemon, client, hello) = fixture.start().await;

    assert!(started.elapsed() < Duration::from_secs(5));
    let error = hello.settings.capture_error.unwrap();
    assert!(error.contains("timed out after 1s"), "{error}");
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(settings["effective"]["capture"]["timeoutSecs"], 1);
}

#[tokio::test]
async fn wrong_types_and_unknown_keys_warn_and_the_rest_applies() {
    let fixture = Fixture::new();
    let text = r#"version = 1
color = "red"
[capture]
enabled = "yes"
timeout_secs = 500
[agent.codex]
command = "/bin/codex"
[terminal]
shell = 5
[env]
KEPT = "k"
"#;
    fixture.write(text);
    let (_daemon, mut client, hello) = fixture.start().await;

    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        kinds(&settings["loaded"]["warnings"]),
        [
            ("color", "unknownKey"),
            ("capture.enabled", "invalidValue"),
            ("capture.timeout_secs", "invalidValue"),
            ("agent.codex", "unknownKey"),
            ("terminal.shell", "invalidValue"),
        ]
        .map(|(path, kind)| (path.to_string(), kind.to_string()))
    );
    assert_eq!(hello.settings.warnings, 5);
    assert_eq!(
        settings["effective"]["capture"],
        json!({ "enabled": true, "timeoutSecs": 10, "status": "ok" })
    );
    assert_eq!(
        settings["file"]["document"]["agent"]["codex"]["command"],
        "/bin/codex"
    );
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["KEPT"], "k");
    assert_eq!(fixture.file(), text, "unknown keys stay in the file");
}

#[tokio::test]
async fn invalid_toml_loads_nothing_and_says_where() {
    let fixture = Fixture::new();
    fixture.write("[env]\nA = \"unclosed\n");
    let (_daemon, mut client, hello) = fixture.start().await;

    let error = hello.settings.error.unwrap();
    assert!(error.contains("line 2, column"), "{error}");
    let settings = client.call("settings.get", None).await.unwrap();
    let status = &settings["file"]["status"]["invalid"];
    assert_eq!(status["line"], 2);
    assert!(status["col"].as_u64().unwrap() >= 1);
    assert_eq!(settings["loaded"]["status"], settings["file"]["status"]);
    assert_eq!(settings["file"]["document"], Value::Null);
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["FROM_PROFILE"], "profile");
    assert_eq!(env["A"], "login");

    let refused = set(
        &client,
        &settings["revision"],
        json!([
            { "op": "set", "path": ["env", "B"], "value": "b" }
        ]),
    )
    .await
    .unwrap_err();
    assert_settings_invalid(&refused);
    assert_eq!(fixture.file(), "[env]\nA = \"unclosed\n");
}

#[tokio::test]
async fn a_newer_version_loads_nothing_and_refuses_writes() {
    let fixture = Fixture::new();
    fixture.write("version = 2\n[env]\nA = \"new\"\n");
    let (_daemon, mut client, hello) = fixture.start().await;

    assert_eq!(
        hello.settings.error.as_deref(),
        Some("written by a newer daemon (version 2); edit by hand or upgrade")
    );
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(
        settings["file"]["status"],
        json!({ "newerVersion": { "version": 2 } })
    );
    assert_eq!(settings["file"]["document"]["env"]["A"], "new");
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["A"], "login");
    let refused = set(
        &client,
        &settings["revision"],
        json!([
            { "op": "remove", "path": ["version"] }
        ]),
    )
    .await
    .unwrap_err();
    assert_settings_invalid(&refused);
}

#[tokio::test]
async fn an_unreadable_file_loads_nothing_and_refuses_writes() {
    let fixture = Fixture::new();
    fixture.write("[env]\nA = \"hidden\"\n");
    let path = fixture.settings_path();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (_daemon, mut client, hello) = fixture.start().await;

    let error = hello.settings.error.unwrap();
    assert!(
        error.starts_with(&format!("can't read {}: ", path.display())),
        "{error}"
    );
    let settings = client.call("settings.get", None).await.unwrap();
    let message = settings["file"]["status"]["unreadable"]["message"]
        .as_str()
        .unwrap();
    assert!(error.ends_with(message), "{error} / {message}");
    assert_eq!(settings["loaded"]["status"], settings["file"]["status"]);
    let env = fixture
        .terminal_env(&mut client, json!({ "root": fixture.home }))
        .await;
    assert_eq!(env["A"], "login");
    let refused = set(
        &client,
        &settings["revision"],
        json!([{ "op": "set", "path": ["env", "B"], "value": "b" }]),
    )
    .await
    .unwrap_err();
    assert_settings_invalid(&refused);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fixture.file(), "[env]\nA = \"hidden\"\n");
}

#[tokio::test]
async fn set_creates_a_missing_file_at_version_1() {
    let fixture = Fixture::new();
    let (_daemon, client, _hello) = fixture.start().await;

    let settings = set(
        &client,
        &Value::Null,
        json!([
            { "op": "set", "path": ["agent", "claude", "env", "CLAUDE_CONFIG_DIR"], "value": "/c" },
            { "op": "set", "path": ["capture", "timeout_secs"], "value": 30 },
            { "op": "set", "path": ["capture", "enabled"], "value": true },
        ]),
    )
    .await
    .unwrap();

    assert_eq!(
        fixture.file(),
        "version = 1\n\n[agent.claude.env]\nCLAUDE_CONFIG_DIR = \"/c\"\n\n[capture]\ntimeout_secs = 30\nenabled = true\n"
    );
    assert_eq!(settings["file"]["status"], "ok");
    assert_eq!(settings["pendingRestart"], true);
    assert_eq!(settings["loaded"]["status"], "missing");
    assert_eq!(
        settings["next"]["agentClaudeEnv"],
        json!({ "CLAUDE_CONFIG_DIR": "/c" })
    );
    assert_eq!(settings["next"]["capture"]["timeoutSecs"], 30);
    assert_eq!(settings["effective"]["capture"]["timeoutSecs"], 10);
    assert_eq!(settings, client.call("settings.get", None).await.unwrap());
}

#[tokio::test]
async fn set_keeps_comments_and_formatting_outside_the_changed_keys() {
    let fixture = Fixture::new();
    fixture.write(
        r#"# my settings
version = 1

[env]
FOO = "keep"   # trailing note
BAR = "gone"
# about baz
BAZ="${A}"

[capture]
# how long
timeout_secs = 10 # seconds
"#,
    );
    let (_daemon, client, _hello) = fixture.start().await;
    let revision = client.call("settings.get", None).await.unwrap()["revision"].clone();

    let settings = set(
        &client,
        &revision,
        json!([
            { "op": "set", "path": ["capture", "timeout_secs"], "value": 30 },
            { "op": "set", "path": ["env", "FOO"], "value": false },
            { "op": "remove", "path": ["env", "BAR"] },
            { "op": "set", "path": ["env", "NEW"], "value": "n" },
        ]),
    )
    .await
    .unwrap();

    assert_eq!(
        fixture.file(),
        r#"# my settings
version = 1

[env]
FOO = false   # trailing note
# about baz
BAZ="${A}"
NEW = "n"

[capture]
# how long
timeout_secs = 30 # seconds
"#
    );
    assert_eq!(
        settings["next"]["env"],
        json!({ "FOO": null, "BAZ": "login", "NEW": "n" })
    );
    assert_eq!(
        settings["effective"]["env"],
        json!({ "FOO": "keep", "BAR": "gone", "BAZ": "login" })
    );
}

#[tokio::test]
async fn false_unsets_only_in_env_tables() {
    let fixture = Fixture::new();
    let (_daemon, client, _hello) = fixture.start().await;

    let settings = set(
        &client,
        &Value::Null,
        json!([
            { "op": "set", "path": ["env", "GONE"], "value": false },
            { "op": "set", "path": ["capture", "enabled"], "value": false },
        ]),
    )
    .await
    .unwrap();

    assert_eq!(settings["next"]["env"], json!({ "GONE": null }));
    assert_eq!(settings["next"]["capture"]["enabled"], false);
    assert_eq!(settings["next"]["capture"]["status"], "disabled");
}

#[tokio::test]
async fn set_refuses_a_stale_revision() {
    let fixture = Fixture::new();
    fixture.write("[env]\nA = \"1\"\n");
    let (_daemon, client, _hello) = fixture.start().await;
    let revision = client.call("settings.get", None).await.unwrap()["revision"].clone();
    fixture.write("[env]\nA = \"by hand\"\n");

    let refused = set(
        &client,
        &revision,
        json!([
            { "op": "set", "path": ["env", "A"], "value": "2" }
        ]),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.protocol_code(), Some(ErrorCode::SettingsChanged));
    let refused = set(&client, &Value::Null, json!([])).await.unwrap_err();
    assert_eq!(refused.protocol_code(), Some(ErrorCode::SettingsChanged));
    assert_eq!(fixture.file(), "[env]\nA = \"by hand\"\n");
}

#[tokio::test]
async fn a_write_that_would_break_the_file_changes_nothing() {
    let fixture = Fixture::new();
    let text = "version = 1\n[env]\nA = \"1\"\n";
    fixture.write(text);
    let (_daemon, client, _hello) = fixture.start().await;
    let revision = client.call("settings.get", None).await.unwrap()["revision"].clone();

    for (ops, bad) in [
        (
            json!([{ "op": "set", "path": ["env", "A"], "value": "2" },
                { "op": "set", "path": ["env"], "value": "x" }]),
            1,
        ),
        (
            json!([{ "op": "set", "path": ["env", "A", "B"], "value": "x" }]),
            0,
        ),
        (
            json!([{ "op": "set", "path": ["agent", "claude"], "value": true }]),
            0,
        ),
        (json!([{ "op": "set", "path": ["version"], "value": 7 }]), 0),
    ] {
        let refused = set(&client, &revision, ops.clone()).await.unwrap_err();
        assert_settings_invalid(&refused);
        assert_eq!(
            refused.data.unwrap().detail,
            Some(json!({ "op": bad })),
            "{ops}"
        );
        assert!(
            refused.message.starts_with(&format!("ops[{bad}]")),
            "{}",
            refused.message
        );
        assert_eq!(fixture.file(), text);
    }
}

#[tokio::test]
async fn a_write_that_only_warns_is_written() {
    let fixture = Fixture::new();
    let (_daemon, client, _hello) = fixture.start().await;

    let settings = set(
        &client,
        &Value::Null,
        json!([
            { "op": "set", "path": ["env", "TERM"], "value": "dumb" },
            { "op": "set", "path": ["agent", "claude", "command"], "value": "claude" },
            { "op": "set", "path": ["something", "new"], "value": 1 },
        ]),
    )
    .await
    .unwrap();

    let mut warnings = kinds(&settings["next"]["warnings"]);
    warnings.sort();
    assert_eq!(
        warnings,
        [
            ("agent.claude.command", "badCommand"),
            ("env.TERM", "protectedVariable"),
            ("something", "unknownKey"),
        ]
        .map(|(path, kind)| (path.to_string(), kind.to_string()))
    );
    assert!(fixture.file().contains("TERM = \"dumb\""));
}

#[tokio::test]
async fn sessions_restored_after_a_shutdown_get_the_saved_settings() {
    let fixture = Fixture::new();
    fixture.write("[env]\nV = \"one\"\n");
    let (mut first, mut client, before) = fixture.start().await;
    let env = fixture
        .terminal_env(
            &mut client,
            json!({ "root": fixture.home, "env": { "MINE": "m" } }),
        )
        .await;
    assert_eq!(env["V"], "one");
    let revision = client.call("settings.get", None).await.unwrap()["revision"].clone();
    set(
        &client,
        &revision,
        json!([{ "op": "set", "path": ["env", "V"], "value": "two" }]),
    )
    .await
    .unwrap();

    let reply = client
        .call("daemon.shutdown", Some(json!({ "restore": true })))
        .await
        .unwrap();
    assert_eq!(reply, json!({}));
    assert!(
        Client::connect(&fixture.host.dirs.socket()).await.is_err(),
        "no connection is accepted once shutdown is answered"
    );
    drop(client);

    let mut second = fixture.host.serve_with(&fixture.env);
    let mut client = second.connect().await;
    let after = client.hello("test").await.unwrap();
    assert_ne!(after.daemon.instance, before.daemon.instance);
    let settings = client.call("settings.get", None).await.unwrap();
    assert_eq!(settings["pendingRestart"], false);
    assert_eq!(settings["effective"]["env"], json!({ "V": "two" }));
    let id = client.call("session.list", None).await.unwrap()["sessions"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut screen = Screen::attach(&mut client, &id).await;
    screen.type_text(&client, "echo \"got-$V-$MINE\"\r");
    screen.wait_for(&mut client, "got-two-m").await;
    first.wait().await;
}

#[tokio::test]
async fn serve_waits_for_an_exiting_instances_lock() {
    let fixture = Fixture::new();
    let held = bitplane_sessiond::pidfile::try_lock(&fixture.host.dirs.pidfile())
        .unwrap()
        .unwrap();

    let mut daemon = fixture.host.serve_with(&fixture.env);
    tokio::time::sleep(Duration::from_secs(1)).await;
    drop(held);

    daemon.connect().await.hello("test").await.unwrap();
}

#[tokio::test]
async fn serve_gives_up_on_a_lock_held_past_the_wait() {
    let fixture = Fixture::new();
    let _held = bitplane_sessiond::pidfile::try_lock(&fixture.host.dirs.pidfile())
        .unwrap()
        .unwrap();
    let started = Instant::now();

    let mut daemon = fixture.host.serve_with(&fixture.env);
    daemon.wait().await;

    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(!fixture.host.dirs.socket().exists());
}

async fn set(client: &Client, revision: &Value, ops: Value) -> Result<Value, RpcError> {
    match client
        .call(
            "settings.set",
            Some(json!({ "revision": revision, "ops": ops })),
        )
        .await
    {
        Ok(settings) => Ok(settings),
        Err(ClientError::Rpc(error)) => Err(error),
        Err(other) => panic!("{other:?}"),
    }
}

fn assert_settings_invalid(error: &RpcError) {
    assert_eq!(error.code, RpcError::INVALID_PARAMS, "{error:?}");
    assert_eq!(error.protocol_code(), Some(ErrorCode::SettingsInvalid));
}

/// Each warning's dotted path and kind, in order.
fn kinds(warnings: &Value) -> Vec<(String, String)> {
    warnings
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| {
            let path: Vec<&str> = warning["path"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part.as_str().unwrap())
                .collect();
            (
                path.join("."),
                warning["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn parse_env(text: &str) -> EnvMap {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn executable(path: &Path, script: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
