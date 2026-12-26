//! The `adjutant` module in a real daemon, with a `claude` that plays scripted
//! exchanges.

mod support;

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bitplane_protocol::{ErrorCode, RpcError};
use bitplane_sessiond::adjutant::Adjutant;
use bitplane_sessiond::adjutant::claude::Timing;
use bitplane_sessiond::agent::Agents;
use bitplane_sessiond::client::{Client, ClientError};
use bitplane_sessiond::env::EnvMap;
use bitplane_sessiond::module::Module;
use bitplane_sessiond::process::ProcessId;
use bitplane_sessiond::session::Sessions;
use serde_json::{Value, json};
use support::{DAEMON_EXE, Host, Stop, TestDaemon, next_event, shell_env, wait_until};

const FAKE: &str = include_str!("fixtures/fake-claude-control.sh");
/// Answers every message with one text, streamed first, among some noise.
const TALKS: &str = r#"
emit '{"type":"system","subtype":"init","session_id":"'"$2"'"}'
while :; do
  expect '"type":"user"'
  take_up
  emit '{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}'
  emit '{"type":"rate_limit_event"}'
  emit '{"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}'
  emit '{"type":"result","subtype":"success"}'
  state idle
done
"#;
/// Works on the first message until it is ended.
const HANGS: &str = "expect '\"type\":\"user\"'\ntake_up\n";

/// The fake `claude`, its script and its plane.
struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    fn new(script: &str) -> Self {
        let fake = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(fake.path("plane")).unwrap();
        std::fs::create_dir(fake.path("bin")).unwrap();
        fake.script(script);
        // Not written and run by this process: a fork in another test could
        // hold it open for writing meanwhile, and running it would fail.
        std::fs::write(fake.path("claude.sh"), FAKE).unwrap();
        let command = format!(
            "printf '#!/bin/sh\\nexec sh {0}/claude.sh \"$@\"\\n' > {0}/bin/claude && chmod +x {0}/bin/claude",
            fake.dir.path().display()
        );
        let written = std::process::Command::new("sh")
            .args(["-c", &command])
            .status();
        assert!(written.unwrap().success());
        fake
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn script(&self, script: &str) {
        std::fs::write(self.path("script"), script).unwrap();
    }

    /// The arguments the last `claude` was started with.
    fn argv(&self) -> String {
        std::fs::read_to_string(self.path("argv")).unwrap_or_default()
    }

    fn env(&self) -> EnvMap {
        let mut env = shell_env(self.dir.path());
        let path = format!("{}:/usr/bin:/bin", self.path("bin").display());
        env.insert("PATH".into(), path);
        env.insert("FAKE".into(), self.dir.path().display().to_string());
        env
    }

    /// For a daemon in a process of its own, which captures the environment
    /// of a shell. This one is never a login shell: on macOS that would put
    /// the host's own directories, and a real `claude`, before the fake's.
    fn host_env(&self, host: &Host) -> EnvMap {
        let shell = self.path("bin/sh-nologin");
        let script =
            "#!/bin/sh\nif [ \"$1 $3\" = \"-l -c\" ]; then eval \"$4\"; exit; fi\nexec /bin/sh\n";
        std::fs::write(&shell, script).unwrap();
        std::fs::set_permissions(&shell, PermissionsExt::from_mode(0o755)).unwrap();
        let mut env = self.env();
        env.insert("SHELL".into(), shell.display().to_string());
        env.insert("HOME".into(), host.home.path().display().to_string());
        env
    }

    async fn daemon(&self) -> TestDaemon {
        // The dir has to be known before the daemon makes its own.
        TestDaemon::start_with_env(modules(&self.path("adjutant")), self.env()).await
    }

    async fn restart(&self, daemon: TestDaemon) -> TestDaemon {
        let modules = modules(&self.path("adjutant"));
        daemon.restart(modules, self.env()).await
    }

    async fn open(&self, client: &Client) -> String {
        let opened = client.call("adjutant.open", Some(self.plane())).await;
        opened.unwrap()["session"]["id"].as_str().unwrap().into()
    }

    fn plane(&self) -> Value {
        json!({ "root": self.path("plane"), "kind": "claude" })
    }

    fn file(&self, session: &str) -> PathBuf {
        self.path("adjutant").join(format!("{session}.jsonl"))
    }

    fn stored(&self, session: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.file(session)).unwrap();
        let lines = text.lines();
        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn modules(dir: &Path) -> Vec<Arc<dyn Module>> {
    let timing = Timing {
        start: Duration::from_secs(10),
        interrupt: Duration::from_millis(300),
        grace: Duration::from_millis(500),
    };
    vec![
        Sessions::module(),
        Agents::claude(PathBuf::from(DAEMON_EXE)),
        Adjutant::with_timing(dir.to_path_buf(), timing),
    ]
}

/// One client attached to one session.
struct Attached {
    client: Client,
    attachment: u32,
    last: u64,
    /// Records by number, as they came.
    records: Vec<(u64, Value)>,
    /// Every other event of the connection.
    others: VecDeque<(String, Value)>,
    acks: bool,
}

impl Attached {
    async fn new(daemon: &TestDaemon, session: &str, after: u64) -> Self {
        Self::with(daemon.connect_hello().await, session, after, true).await
    }

    async fn with(client: Client, session: &str, after: u64, acks: bool) -> Self {
        let params = json!({ "session": session, "after": after });
        let reply = client.call("adjutant.attach", Some(params)).await.unwrap();
        Self {
            client,
            attachment: reply["attachment"].as_u64().unwrap() as u32,
            last: reply["last"].as_u64().unwrap(),
            records: Vec::new(),
            others: VecDeque::new(),
            acks,
        }
    }

    /// Reads one event; `false` when none comes for `wait`.
    async fn read(&mut self, wait: Duration) -> bool {
        let Ok(event) = tokio::time::timeout(wait, self.client.next_event()).await else {
            return false;
        };
        let event = event.expect("connection open");
        let mut params = event.params.unwrap();
        if event.method != "adjutant.record" {
            self.others.push_back((event.method, params));
            return true;
        }
        assert_eq!(params["attachment"], self.attachment);
        let n = params["n"].as_u64().unwrap();
        self.records.push((n, params["record"].take()));
        if self.acks {
            self.ack(n);
        }
        true
    }

    fn ack(&self, n: u64) {
        let params = json!({ "attachment": self.attachment, "n": n });
        self.client.notify("adjutant.ack", Some(params));
    }

    /// Reads on until a message like `like` came, and returns its record.
    async fn until(&mut self, like: Value) -> Value {
        let mut seen = 0;
        loop {
            while let Some((_, record)) = self.records.get(seen) {
                seen += 1;
                if matches(&record["m"], &like) {
                    return record.clone();
                }
            }
            let came = self.read(Duration::from_secs(10)).await;
            assert!(came, "no {like} in {:?}", self.records);
        }
    }

    fn numbers(&self) -> Vec<u64> {
        self.records.iter().map(|(n, _)| *n).collect()
    }
}

/// Whether `value` has everything `like` has.
fn matches(value: &Value, like: &Value) -> bool {
    match like {
        Value::Object(fields) => fields.iter().all(|(key, like)| matches(&value[key], like)),
        _ => value == like,
    }
}

fn kinds(records: &[Value]) -> Vec<(String, String)> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let kinds = records
        .iter()
        .map(|r| (text(&r["from"]), text(&r["m"]["type"])));
    kinds.collect()
}

async fn say(client: &Client, session: &str, text: &str) -> Result<Value, RpcError> {
    say_with(client, session, text, json!({})).await
}

async fn say_with(
    client: &Client,
    session: &str,
    text: &str,
    settings: Value,
) -> Result<Value, RpcError> {
    let message = json!({ "id": uuid::Uuid::new_v4().to_string(), "text": text });
    let params = json!({ "session": session, "message": message, "settings": settings });
    call(client, "adjutant.send", params).await
}

async fn call(client: &Client, method: &str, params: Value) -> Result<Value, RpcError> {
    match client.call(method, Some(params)).await {
        Ok(reply) => Ok(reply),
        Err(ClientError::Rpc(error)) => Err(error),
        Err(error) => panic!("{error:?}"),
    }
}

/// The module's own code of a refusal.
/// Opens a terminal in the plane; its number.
async fn terminal(fake: &Fake, client: &Client) -> u64 {
    let root = json!({ "root": fake.path("plane") });
    let opened = client.call("session.open", Some(root)).await.unwrap();
    opened["session"]["seq"].as_u64().unwrap()
}

/// Watches the sessions; the oldest one.
async fn watched(client: &Client) -> Value {
    let listed = client.call("adjutant.watch", None).await.unwrap();
    listed["sessions"][0].clone()
}

fn code(outcome: Result<Value, RpcError>) -> String {
    let data = outcome.expect_err("it must be refused").data.unwrap();
    assert_eq!(
        data.code,
        ErrorCode::Unknown,
        "ADJUTANT is no protocol code"
    );
    data.detail.unwrap()["code"].as_str().unwrap().into()
}

async fn agents(client: &Client) -> Vec<Value> {
    let list = client.call("agent.list", None).await.unwrap();
    list["agents"].as_array().unwrap().clone()
}

/// Waits until the session, for a client that watches, is as `like`.
async fn until_changed(client: &mut Client, like: Value) -> Value {
    loop {
        let event = next_event(client, "adjutant.changed").await;
        if matches(&event["session"], &like) {
            return event["session"].clone();
        }
    }
}

#[tokio::test]
async fn two_clients_see_the_same_conversation_and_only_its_messages_are_stored() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let mut one = Attached::new(&daemon, &id, 0).await;
    let mut two = Attached::new(&daemon, &id, 0).await;

    say(&client, &id, "\n  Say hello.\nPlease").await.unwrap();
    for attached in [&mut one, &mut two] {
        attached.until(json!({ "state": "idle" })).await;
    }

    assert_eq!(one.records, two.records);
    let stored = fake.stored(&id);
    let received: Vec<Value> = one.records.iter().map(|(_, r)| r.clone()).collect();
    assert_eq!(received, stored);
    let expected = [
        ("daemon", "spawn"),
        ("client", "message"),
        ("agent", "system"),
        ("agent", "assistant"),
        ("agent", "result"),
        ("agent", "system"),
    ];
    let expected = expected.map(|(from, kind)| (from.to_string(), kind.to_string()));
    assert_eq!(kinds(&stored), expected);
    assert_eq!(
        stored[0]["m"],
        json!({ "type": "spawn", "kind": "claude", "version": "2.1.358" })
    );
    assert_eq!(stored[1]["m"]["text"], "\n  Say hello.\nPlease");
    let live = one.others.iter().find(|(m, _)| m == "adjutant.live");
    let (_, live) = live.expect("the text came live");
    assert_eq!(live["record"]["m"]["event"]["delta"]["text"], "Hel");

    let (_, options) = one
        .others
        .iter()
        .find(|(method, _)| method == "adjutant.options")
        .expect("what can be chosen");
    assert_eq!(options["efforts"], json!(["low", "high"]));
    assert_eq!(options["commands"], json!([{ "name": "compact" }]));
    let everything = format!("{:?}{:?}{stored:?}", one.others, one.records);
    assert!(!everything.contains("someone@example.com"), "{everything}");

    let mode = std::fs::metadata(fake.file(&id)).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    let agent = &agents(&client).await[0];
    assert_eq!(agent["runBy"], json!({ "module": "adjutant", "id": id }));
    assert_eq!(agent["tracking"], "module");
    assert_eq!(agent["session"], Value::Null);
    assert_eq!(agent["name"], "Say hello.");
}

#[tokio::test]
async fn sessions_are_numbered_together_with_terminals_also_after_a_restart() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let first = terminal(&fake, &client).await;
    fake.open(&client).await;
    let last = terminal(&fake, &client).await;
    let seq = watched(&client).await["seq"].as_u64().unwrap();
    assert!(first < seq && seq < last, "{first} {seq} {last}");

    let opened = client.call("adjutant.open", Some(fake.plane())).await;
    let newest = opened.unwrap()["session"]["seq"].as_u64().unwrap();
    assert!(newest > last);
    drop(client);
    let daemon = fake.restart(daemon).await;
    let client = daemon.connect_hello().await;
    assert_eq!(watched(&client).await["seq"], json!(seq));
    assert!(terminal(&fake, &client).await > newest);
}

#[tokio::test]
async fn a_session_was_last_active_when_its_turn_ended() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let mut client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let opened = watched(&client).await;
    assert_eq!(opened["lastActiveAt"], opened["createdAt"]);

    tokio::time::sleep(Duration::from_millis(5)).await;
    say(&client, &id, "Hi").await.unwrap();
    let busy = until_changed(&mut client, json!({ "state": "busy" })).await;
    assert_eq!(busy["lastActiveAt"], opened["createdAt"]);
    let idle = until_changed(&mut client, json!({ "state": "idle" })).await;
    assert!(idle["lastActiveAt"].as_u64() > opened["createdAt"].as_u64());
    drop(client);

    let daemon = fake.restart(daemon).await;
    let client = daemon.connect_hello().await;
    assert_eq!(watched(&client).await["lastActiveAt"], idle["lastActiveAt"]);
}

#[tokio::test]
async fn the_permission_modes_say_what_to_call_them_and_where_to_offer_them() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let mut attached = Attached::new(&daemon, &id, 0).await;
    let options = loop {
        assert!(attached.read(Duration::from_secs(10)).await);
        let options = attached.others.iter().find(|e| e.0 == "adjutant.options");
        if let Some((_, params)) = options {
            break params.clone();
        }
    };
    assert_eq!(
        options["permissionModes"],
        json!([
            { "value": "default", "label": "Ask", "offerWith": ["plan"] },
            { "value": "acceptEdits", "label": "Accept edits", "offerWith": ["plan", "edit"] },
            { "value": "plan", "label": "Plan", "offerWith": [] },
            { "value": "auto", "label": "Auto", "offerWith": [] },
        ])
    );
}

#[tokio::test]
async fn only_clients_that_watch_hear_of_sessions() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let mut watching = daemon.connect_hello().await;
    let mut other = daemon.connect_hello().await;
    let listed = watching.call("adjutant.watch", None).await.unwrap();
    assert_eq!(listed, json!({ "sessions": [] }));

    let id = fake.open(&other).await;
    say(&other, &id, "Hi").await.unwrap();
    until_changed(&mut watching, json!({ "state": "busy" })).await;
    let like = json!({ "state": "idle", "context": { "used": 1200, "max": 400000 } });
    let session = until_changed(&mut watching, like).await;
    assert_eq!(session["id"], json!(id));
    assert_eq!(session["settings"], json!({ "permissionMode": "default" }));

    let listed = other.call("adjutant.watch", None).await.unwrap();
    assert_eq!(listed["sessions"], json!([session]));
    let closed = json!({ "session": id });
    call(&other, "adjutant.close", closed.clone())
        .await
        .unwrap();
    assert_eq!(next_event(&mut watching, "adjutant.removed").await, closed);
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(100), other.next_event()).await
    {
        let early = event.method == "adjutant.changed"
            && event.params.unwrap()["session"]["state"] == "busy";
        assert!(!early, "it wasn't watching then");
    }
}

#[tokio::test]
async fn a_reconnecting_client_gets_what_it_missed_and_nothing_twice() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let mut first = Attached::new(&daemon, &id, 0).await;
    say(&client, &id, "One").await.unwrap();
    first.until(json!({ "state": "idle" })).await;
    let seen = first.records.len() as u64;
    drop(first);

    say(&client, &id, "Two").await.unwrap();
    let mut second = Attached::new(&daemon, &id, seen).await;
    second.until(json!({ "state": "idle" })).await;

    let stored = fake.stored(&id);
    assert_eq!(
        second.numbers(),
        (seen + 1..=stored.len() as u64).collect::<Vec<_>>()
    );
    assert_eq!(second.records[0].1["m"]["text"], "Two");
}

#[tokio::test]
async fn a_slow_client_is_waited_for_and_misses_no_record() {
    // Ten records of about 300 kB.
    let fake = Fake::new(
        r#"
big=$(head -c 300000 /dev/zero | tr '\0' x)
expect '"type":"user"'
take_up
for i in 1 2 3 4 5 6 7 8 9 10; do emit '{"type":"assistant","text":"'"$big"'"}'; done
state idle
"#,
    );
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let slow = daemon.connect_hello().await;
    let mut slow = Attached::with(slow, &id, 0, false).await;
    let mut quick = Attached::new(&daemon, &id, 0).await;

    say(&client, &id, "Go").await.unwrap();
    quick.until(json!({ "state": "idle" })).await;
    while slow.read(Duration::from_millis(300)).await {}

    let sent: usize = slow.records.iter().map(|(_, r)| r.to_string().len()).sum();
    assert!(sent > 500_000 && sent <= 1024 * 1024, "{sent}");
    slow.acks = true;
    slow.ack(*slow.numbers().last().unwrap());
    slow.until(json!({ "state": "idle" })).await;
    assert_eq!(slow.records, quick.records);
}

#[tokio::test]
async fn a_client_that_is_behind_still_gets_the_end_of_a_closed_conversation() {
    // Ten records of about 300 kB.
    let fake = Fake::new(
        r#"
big=$(head -c 300000 /dev/zero | tr '\0' x)
expect '"type":"user"'
take_up
for i in 1 2 3 4 5 6 7 8 9 10; do emit '{"type":"assistant","text":"'"$big"'"}'; done
state idle
"#,
    );
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let slow = daemon.connect_hello().await;
    let mut slow = Attached::with(slow, &id, 0, false).await;
    let mut quick = Attached::new(&daemon, &id, 0).await;
    say(&client, &id, "Go").await.unwrap();
    quick.until(json!({ "state": "idle" })).await;
    while slow.read(Duration::from_millis(300)).await {}

    let session = json!({ "session": id });
    call(&client, "adjutant.close", session).await.unwrap();
    quick.until(json!({ "type": "closed" })).await;
    slow.acks = true;
    slow.ack(*slow.numbers().last().unwrap());
    slow.until(json!({ "type": "closed" })).await;

    assert_eq!(slow.records, quick.records);
}

#[tokio::test]
async fn the_first_answer_to_an_approval_wins() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
ask a1 Bash '{"command":"ls"}'
expect '"behavior"'
state idle
"#,
    );
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let other = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let mut attached = Attached::new(&daemon, &id, 0).await;
    say(&client, &id, "Go").await.unwrap();
    attached.until(json!({ "type": "control_request" })).await;
    let mut state = agents(&client).await[0]["state"].clone();
    while state["kind"] != "waiting" {
        state = agents(&client).await[0]["state"].clone();
    }
    assert_eq!(state["reason"], "permission");

    let answer = |answer: Value| json!({ "session": id, "ask": "a1", "answer": answer });
    let allow = answer(json!({ "type": "allow" }));
    let deny = answer(json!({ "type": "deny" }));
    call(&client, "adjutant.answer", allow).await.unwrap();
    let late = call(&other, "adjutant.answer", deny).await;

    assert_eq!(code(late), "ASK_GONE");
    let answered = attached.until(json!({ "type": "answered" })).await;
    assert_eq!(
        answered["m"],
        json!({ "type": "answered", "ask": "a1", "answer": { "type": "allow" } })
    );
    attached.until(json!({ "state": "idle" })).await;
    let answers = fake.stored(&id);
    let answers = answers.iter().filter(|r| r["m"]["type"] == "answered");
    assert_eq!(answers.count(), 1);
}

#[tokio::test]
async fn a_message_is_refused_with_a_reason() {
    let fake = Fake::new(HANGS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;

    assert_eq!(code(say(&client, "nope", "Hi").await), "UNKNOWN_SESSION");
    assert_eq!(
        code(say(&client, &id, " /clear now").await),
        "UNSUPPORTED_COMMAND"
    );
    let settings = json!({ "effort": "extreme" });
    let refused = say_with(&client, &id, "Hi", settings).await;
    assert_eq!(code(refused), "SETTINGS_REFUSED");
    let settings = json!({ "permissionMode": "bypassPermissions" });
    let refused = say_with(&client, &id, "Hi", settings).await;
    assert_eq!(code(refused), "SETTINGS_REFUSED");
    // Nothing of these is in the conversation.
    assert_eq!(fake.stored(&id).len(), 1);

    say(&client, &id, "Hi").await.unwrap();
    assert_eq!(code(say(&client, &id, "More").await), "TURN_RUNNING");
}

#[tokio::test]
async fn an_old_claude_is_shown_on_the_session_and_an_update_is_picked_up() {
    let fake = Fake::new(TALKS);
    std::fs::write(fake.path("version"), "2.0.0").unwrap();
    let daemon = fake.daemon().await;
    let mut client = daemon.connect_hello().await;
    client.call("adjutant.watch", None).await.unwrap();
    let id = fake.open(&client).await;

    let like = json!({ "error": { "code": "AGENT_TOO_OLD" } });
    let session = until_changed(&mut client, like).await;
    let message = session["error"]["message"].as_str().unwrap();
    assert!(message.contains("update Claude Code"), "{message}");
    assert_eq!(code(say(&client, &id, "Hi").await), "AGENT_TOO_OLD");

    std::fs::write(fake.path("version"), "2.1.400").unwrap();
    say(&client, &id, "Hi").await.unwrap();
    let session = until_changed(&mut client, json!({ "state": "busy" })).await;
    assert_eq!(session["error"], Value::Null);
}

#[tokio::test]
async fn a_restart_cuts_the_turn_and_the_next_message_goes_on() {
    let fake = Fake::new(HANGS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let settings = json!({ "model": "haiku" });
    say_with(&client, &id, "Go", settings.clone())
        .await
        .unwrap();
    let agent_session = agents(&client).await[0]["agentSession"].clone();
    drop(client);

    fake.script(TALKS);
    // Half a record, as a crash of the host leaves it.
    let daemon = {
        let daemon = fake.restart(daemon).await;
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(fake.file(&id));
        std::io::Write::write_all(&mut file.unwrap(), b"{\"at\":1,\"fr").unwrap();
        fake.restart(daemon).await
    };
    let client = daemon.connect_hello().await;
    let listed = client.call("adjutant.watch", None).await.unwrap();
    assert_eq!(listed["sessions"][0]["id"], json!(id));
    assert_eq!(listed["sessions"][0]["state"], "idle");
    assert_eq!(listed["sessions"][0]["settings"], settings);
    let stored = fake.stored(&id);
    assert_eq!(stored.last().unwrap()["m"], json!({ "type": "cut" }));
    let cuts = stored.iter().filter(|r| r["m"]["type"] == "cut");
    assert_eq!(cuts.count(), 1);

    let mut attached = Attached::new(&daemon, &id, 0).await;
    assert_eq!(attached.last, stored.len() as u64);
    say(&client, &id, "Again").await.unwrap();
    attached.until(json!({ "text": "Again" })).await;
    attached.until(json!({ "type": "result" })).await;
    let argv = fake.argv();
    let resumed = format!("--resume\n{}\n", agent_session.as_str().unwrap());
    assert!(argv.ends_with(&resumed), "{argv}");
}

#[tokio::test]
async fn what_a_killed_daemon_left_is_ended_and_its_turn_is_cut() {
    let fake = Fake::new(&format!("echo $$ > \"$FAKE/pid\"\n{HANGS}exec sleep 300\n"));
    let host = Host::new();
    let env = fake.host_env(&host);
    let mut daemon = host.serve_with(&env);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let id = fake.open(&client).await;
    say(&client, &id, "Go").await.unwrap();
    let pid = || std::fs::read_to_string(fake.path("pid")).unwrap_or_default();
    let left = ProcessId::of(pid().trim().parse().unwrap()).unwrap();
    daemon.stop(&client, Stop::Sigkill).await;
    assert!(left.is_alive());

    fake.script(TALKS);
    let mut daemon = host.serve_with(&env);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    say(&client, &id, "Again").await.unwrap();

    assert!(!left.is_alive(), "ended before the next one started");
    let dir = host.dirs.state.parent().unwrap().join("adjutant");
    let stored = std::fs::read_to_string(dir.join(format!("{id}.jsonl"))).unwrap();
    let cut = stored.find("\"type\":\"cut\"").unwrap();
    assert!(cut < stored.find("Again").unwrap());
    daemon.shutdown(&client, false).await;
}

#[tokio::test]
async fn a_daemon_killed_while_only_background_work_waits_cut_no_turn() {
    let fake = Fake::new("ask a1 Bash '{\"command\":\"ls\"}'\n");
    let host = Host::new();
    let env = fake.host_env(&host);
    let mut daemon = host.serve_with(&env);
    let mut client = daemon.connect().await;
    client.hello("test").await.unwrap();
    client.call("adjutant.watch", None).await.unwrap();
    let id = fake.open(&client).await;
    until_changed(&mut client, json!({ "state": "waiting" })).await;
    daemon.stop(&client, Stop::Sigkill).await;

    let mut daemon = host.serve_with(&env);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();

    let dir = host.dirs.state.parent().unwrap().join("adjutant");
    let stored = std::fs::read_to_string(dir.join(format!("{id}.jsonl"))).unwrap();
    assert!(!stored.contains("\"type\":\"cut\""), "{stored}");
    daemon.shutdown(&client, false).await;
}

#[tokio::test]
async fn an_open_conversation_is_kept_from_terminals_and_a_closed_one_resumes_there() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    let mut attached = Attached::new(&daemon, &id, 0).await;
    say(&client, &id, "Hi").await.unwrap();
    attached.until(json!({ "state": "idle" })).await;
    let agent_session = agents(&client).await[0]["agentSession"].clone();
    let resume = json!({
        "root": fake.path("plane"),
        "agent": { "kind": "claude", "resume": agent_session },
    });

    let error = call(&client, "session.open", resume.clone()).await;
    let data = error.unwrap_err().data.unwrap();
    assert_eq!((data.code, data.detail), (ErrorCode::AgentLive, None));

    let session = json!({ "session": id });
    call(&client, "adjutant.close", session).await.unwrap();
    attached.until(json!({ "type": "closed" })).await;
    let released = agents(&client).await;
    assert_eq!(released[0]["state"], json!({ "kind": "exited" }));
    assert_eq!(released[0].get("runBy"), None);
    assert!(fake.file(&id).exists());

    let opened = call(&client, "session.open", resume).await.unwrap();
    let agent = &agents(&client).await[0];
    assert_eq!(agent["session"], opened["session"]["id"]);
    assert_eq!(agent["tracking"], "hooks");
}

#[tokio::test]
async fn a_session_without_a_message_leaves_nothing_behind() {
    let fake = Fake::new(TALKS);
    let daemon = fake.daemon().await;
    let client = daemon.connect_hello().await;
    let id = fake.open(&client).await;
    assert_eq!(agents(&client).await.len(), 1);

    let session = json!({ "session": id });
    call(&client, "adjutant.close", session).await.unwrap();

    assert!(agents(&client).await.is_empty());
    assert!(!fake.file(&id).exists());
}

#[tokio::test]
async fn a_shutdown_without_restore_closes_the_sessions() {
    let fake = Fake::new(HANGS);
    let host = Host::new();
    let env = fake.host_env(&host);
    let mut daemon = host.serve_with(&env);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let id = fake.open(&client).await;
    say(&client, &id, "Go").await.unwrap();
    daemon.shutdown(&client, false).await;

    let dir = host.dirs.state.parent().unwrap().join("adjutant");
    let stored = std::fs::read_to_string(dir.join(format!("{id}.jsonl"))).unwrap();
    let last = stored.lines().last().unwrap();
    assert!(last.contains("\"type\":\"closed\""), "{last}");
    assert!(stored.contains("\"type\":\"cut\""));
    let mut daemon = host.serve_with(&env);
    let client = daemon.connect().await;
    client.hello("test").await.unwrap();
    let listed = client.call("adjutant.watch", None).await.unwrap();
    assert_eq!(listed, json!({ "sessions": [] }));
}

#[tokio::test]
async fn a_second_daemon_of_the_instance_leaves_the_conversations_alone() {
    let fake = Fake::new(TALKS);
    let mut first = fake.daemon().await;
    let client = first.connect_hello().await;
    fake.open(&client).await;
    let adjutant = |hello: bitplane_protocol::HelloResult| {
        let mut capabilities = hello.capabilities.into_iter();
        capabilities.find(|c| c.module == "adjutant").unwrap()
    };

    let second = fake.daemon().await;
    let hello = second.connect().await.hello("test").await.unwrap();
    let capability = adjutant(hello);
    assert!(!capability.available);
    let reason = capability.reason.unwrap();
    assert!(reason.contains("another daemon instance"), "{reason}");

    drop(client);
    first.stop().await.unwrap();
    let third = fake.daemon().await;
    let hello = third.connect().await.hello("test").await.unwrap();
    assert_eq!(adjutant(hello).info, Some(json!({ "contract": 1 })));
}

#[tokio::test]
async fn a_claude_that_dies_is_started_again_for_the_next_message() {
    let fake = Fake::new("expect '\"type\":\"user\"'\ntake_up\necho 'out of luck' >&2\nexit 3\n");
    let daemon = fake.daemon().await;
    let mut client = daemon.connect_hello().await;
    client.call("adjutant.watch", None).await.unwrap();
    let id = fake.open(&client).await;
    say(&client, &id, "Hi").await.unwrap();

    let like = json!({ "state": "idle", "error": { "code": "FAILED" } });
    let session = until_changed(&mut client, like).await;
    assert_eq!(session["error"]["message"], "out of luck");
    let stored = fake.stored(&id);
    assert_eq!(stored.last().unwrap()["m"], json!({ "type": "cut" }));

    fake.script(TALKS);
    say(&client, &id, "Again").await.unwrap();
    wait_until(|| fake.stored(&id).iter().any(|r| r["m"]["type"] == "result")).await;
}

/// With the `claude` on `PATH`, signed in as you; it costs a few cents:
///
/// `scripts/build-env.sh cargo test --test adjutant -- --ignored`
#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn a_real_conversation_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let env: EnvMap = std::env::vars().collect();
    let adjutant = dir.path().join("adjutant");
    let daemon = TestDaemon::start_with_env(modules(&adjutant), env.clone()).await;
    let client = daemon.connect_hello().await;
    let plane = json!({ "root": dir.path(), "kind": "claude" });
    let opened = call(&client, "adjutant.open", plane).await.unwrap();
    let id = opened["session"]["id"].as_str().unwrap().to_string();
    let settings = json!({ "model": "haiku" });
    let mut attached = Attached::new(&daemon, &id, 0).await;
    let text = "Remember the word pelican. Answer only: ok";
    say_with(&client, &id, text, settings.clone())
        .await
        .unwrap();
    attached.until(json!({ "type": "result" })).await;
    drop((client, attached));

    let daemon = daemon.restart(modules(&adjutant), env).await;
    let client = daemon.connect_hello().await;
    let last = {
        let probe = Attached::new(&daemon, &id, 0).await;
        probe.last
    };
    let mut attached = Attached::new(&daemon, &id, last).await;
    let text = "Which word? Answer with it only.";
    say_with(&client, &id, text, settings).await.unwrap();
    let result = attached.until(json!({ "type": "result" })).await;
    let answer = result["m"]["result"].as_str().unwrap().to_lowercase();
    assert!(answer.contains("pelican"), "{answer}");

    let session = json!({ "session": id });
    call(&client, "adjutant.close", session).await.unwrap();
}
