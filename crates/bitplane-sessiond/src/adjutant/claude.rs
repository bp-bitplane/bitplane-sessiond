//! Claude Code without a terminal: one long-lived `claude` per conversation,
//! driven over its stream-json control protocol. What Claude prints is passed
//! on as it is; the driver reads only what it has to act on. The protocol is
//! documented in part, so everything read here is optional.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bitplane_protocol::agent::AgentError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{self, claude::Claude as ClaudeAdapter};
use crate::module::AgentSetup;
use crate::process::{ProcessId, end_tree};
use crate::settings::PARENT_SESSION_VARS;

/// The only version this driver was tested with; older ones are refused.
pub const MIN_VERSION: [u32; 3] = [2, 1, 358];

/// The permission modes a user can pick, in the order to offer them.
/// `bypassPermissions` is left out on purpose, though the user's own settings
/// can still turn it on.
pub const PERMISSION_MODES: &[PermissionMode] = &[
    // First, so that a stray Enter on a plan doesn't accept every edit.
    PermissionMode {
        value: "default",
        label: "Ask",
        offer_with: &[Approval::Plan],
    },
    PermissionMode {
        value: "acceptEdits",
        label: "Accept edits",
        offer_with: &[Approval::Plan, Approval::Edit],
    },
    PermissionMode {
        value: "plan",
        label: "Plan",
        offer_with: &[],
    },
    PermissionMode {
        value: "auto",
        label: "Auto",
        offer_with: &[],
    },
];

/// How many of the last stderr lines explain an exit.
const STDERR_LINES: usize = 20;
/// How long output is still read after the exit: a process that outlived
/// Claude can hold it open.
const DRAIN: Duration = Duration::from_secs(1);

const ENV: &[(&str, &str)] = &[
    // Without it Claude never says that it is idle.
    ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
    // A sub-agent in the background doesn't keep a turn from ending.
    ("CLAUDE_CODE_BG_TASKS_REPORT_RUNNING", "0"),
];

const ARGS: &[&str] = &[
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    "--permission-prompt-tool",
    "stdio",
    "--setting-sources",
    "user,project,local",
];

/// A running `claude`. It lives until [`Claude::end`], also when this is dropped.
pub struct Claude {
    shared: Arc<Shared>,
    process: ProcessId,
    version: String,
    exited: watch::Receiver<bool>,
    timing: Timing,
}

/// What a `claude` does, in order; [`Event::Exited`] is the last one.
pub type Events = mpsc::UnboundedReceiver<Event>;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A message of Claude's own. Answers to the driver's requests are left
    /// out: they hold account data.
    Message(Value),
    /// The current status; the same one can come twice.
    Status(Status),
    /// A line on stderr, such as that the folder isn't trusted and its allow
    /// rules are ignored, or why Claude didn't take the stored settings.
    Notice(String),
    /// What there is to choose from, whenever Claude reports it.
    Options(Options),
    Exited(Exit),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exit {
    /// It ended in the middle of a turn.
    pub cut: bool,
    /// Why, unless it was asked to end.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// How many commands and sub-agents go on in the background.
    pub background: usize,
    /// As Claude names it.
    pub permission_mode: Option<String>,
    /// The id Claude has the conversation under. It can change.
    pub agent_session: String,
    /// As of the end of the last turn.
    pub context: Option<Context>,
    /// A turn runs. It can wait without one, for the approval of background work.
    pub in_turn: bool,
    /// While waiting: all it waits for is answers to questions.
    pub question: bool,
    /// The API error the last turn ended on.
    pub last_error: Option<AgentError>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Busy,
    /// For an answer to an approval or a question.
    Waiting,
}

/// In tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Context {
    pub used: u64,
    pub max: u64,
}

/// What Claude lets the user choose from, in Claude's own form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Options {
    pub models: Value,
    pub commands: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionMode {
    /// As Claude names it.
    pub value: &'static str,
    /// What to call it for the user.
    pub label: &'static str,
    /// The approvals that can be given together with a switch to it.
    pub offer_with: &'static [Approval],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Approval {
    Plan,
    Edit,
}

/// What becomes of a message of Claude's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Stored,
    /// Only for who is watching: the text comes again, whole, in a message.
    Live,
    /// Says nothing about the conversation.
    Dropped,
}

/// By the agent session id.
#[derive(Debug, Clone)]
pub enum Conversation {
    /// Has had no turn. Claude refuses an id it already knows.
    New(String),
    Resume(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// `None` is what Claude's own settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `None` is what Claude's own settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// `None` leaves it: Claude can't go back to what its settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// A user's answer, the same for every agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Answer {
    Allow {
        /// The permission mode from now on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Answers {
        /// By the id of the question, which for Claude is its text.
        answers: BTreeMap<String, Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// Claude no longer has the conversation to resume.
    NoConversation,
    /// Older than [`MIN_VERSION`].
    TooOld(String),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// A turn is running.
    Busy,
    Exited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerError {
    /// Answered already, or withdrawn.
    Gone,
    /// Not an answer to this: answers to an approval, or a mode that isn't offered.
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// The turn is ending; background work goes on.
    Interrupted,
    /// Claude didn't react, so the process was ended.
    Ended,
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// For Claude to get ready, the user's start hooks included.
    pub start: Duration,
    /// For an answer to a stop.
    pub interrupt: Duration,
    /// Between SIGTERM and SIGKILL.
    pub grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(60),
            interrupt: Duration::from_secs(5),
            grace: Duration::from_secs(5),
        }
    }
}

struct Shared {
    /// Lines for Claude's stdin.
    input: mpsc::UnboundedSender<String>,
    events: mpsc::UnboundedSender<Event>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// As last sent.
    status: Status,
    options: Options,
    /// Claude's own word on whether it works.
    running: bool,
    /// A message Claude hasn't taken up yet, by its id. Until then an `idle`
    /// is about what Claude did before.
    pending: Option<String>,
    /// Open approvals and questions, by the id of Claude's request.
    asks: HashMap<String, Ask>,
    /// The driver's own open requests.
    requests: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    stderr: VecDeque<String>,
    /// Set once the driver ends the process: how its exit will be reported.
    ending: Option<Exit>,
    exited: bool,
}

struct Ask {
    question: bool,
    input: Value,
}

impl Claude {
    /// [`Claude::spawn`], then [`Claude::ready`]. Run it to its end: dropped
    /// halfway, it leaves a process nobody ends.
    pub async fn start(
        setup: &AgentSetup,
        cwd: &Path,
        conversation: Conversation,
        settings: &Settings,
        timing: Timing,
    ) -> Result<(Self, Events), StartError> {
        let (claude, events) = Self::spawn(setup, cwd, conversation, timing).await?;
        claude.ready(settings).await?;
        Ok((claude, events))
    }

    /// Starts `claude` in `cwd`. Nothing but [`Claude::ready`] and
    /// [`Claude::end`] may be called on it until it is ready.
    pub async fn spawn(
        setup: &AgentSetup,
        cwd: &Path,
        conversation: Conversation,
        timing: Timing,
    ) -> Result<(Self, Events), StartError> {
        let binary = agent::binary(&ClaudeAdapter, setup).map_err(StartError::Failed)?;
        let version = tokio::time::timeout(timing.start, version(&binary, setup))
            .await
            .unwrap_or_else(|_| {
                Err(StartError::Failed("claude --version did not answer".into()))
            })?;

        let (flag, agent_session) = match conversation {
            Conversation::New(id) => ("--session-id", id),
            Conversation::Resume(id) => ("--resume", id),
        };
        let mut child = command(&binary, setup)
            .args(ARGS)
            .args([flag, &agent_session])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A signal to the daemon's group isn't meant for it.
            .process_group(0)
            .spawn()
            .map_err(|error| StartError::Failed(format!("couldn't start claude: {error}")))?;
        let process = child.id().and_then(ProcessId::of);

        let (input, lines) = mpsc::unbounded_channel();
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            input,
            events,
            inner: Mutex::new(Inner {
                status: Status {
                    agent_session,
                    ..Status::default()
                },
                ..Inner::default()
            }),
        });
        tokio::spawn(write(child.stdin.take().expect("piped"), lines));
        let (exit, exited) = watch::channel(false);
        tokio::spawn(shared.clone().run(child, exit));
        let Some(process) = process else {
            return Err(shared.start_error("it exited at once"));
        };

        let claude = Self {
            shared,
            process,
            version,
            exited,
            timing,
        };
        Ok((claude, receiver))
    }

    /// Waits until it takes a message; one that doesn't get there is ended.
    pub async fn ready(&self, settings: &Settings) -> Result<(), StartError> {
        let ready = tokio::time::timeout(self.timing.start, self.get_ready(settings)).await;
        match ready.unwrap_or_else(|_| Err("it did not get ready in time".into())) {
            Ok(()) => Ok(()),
            Err(error) => {
                let error = self.shared.start_error(&error);
                self.end().await;
                Err(error)
            }
        }
    }

    async fn get_ready(&self, settings: &Settings) -> Result<(), String> {
        // Lets background sub-agents live on when a turn is stopped.
        let initialize = json!({ "subtype": "initialize", "perTaskStopAffordance": true });
        let mut ready = self.shared.request(initialize).await?;
        let options = Options {
            models: ready["models"].take(),
            commands: ready["commands"].take(),
        };
        self.shared.lock().options = options.clone();
        let _ = self.shared.events.send(Event::Options(options));
        let mode = ready["current_permission_mode"].as_str().map(String::from);
        self.shared
            .update(|inner| inner.status.permission_mode = mode);
        // Also without a choice: a resumed conversation keeps its last model.
        if let Err(error) = self.configure(settings).await {
            // Such as a model that is gone; the conversation still works.
            tracing::warn!(%error, "claude didn't take the stored settings");
            let _ = self.shared.events.send(Event::Notice(error));
        }
        Ok(())
    }

    /// Saved by the daemon, so that the next one can end what this one left.
    pub fn process(&self) -> &ProcessId {
        &self.process
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn options(&self) -> Options {
        self.shared.lock().options.clone()
    }

    pub fn in_turn(&self) -> bool {
        self.shared.lock().in_turn()
    }

    /// Whether `text` is a command that would move Claude to another
    /// conversation: `/clear`, or what else Claude calls it.
    pub fn refuses(&self, text: &str) -> bool {
        let word = text.split_whitespace().next().unwrap_or_default();
        let Some(name) = word.strip_prefix('/') else {
            return false;
        };
        let options = self.options();
        let commands = options.commands.as_array().into_iter().flatten();
        let mut aliases = commands
            .filter(|command| command["name"] == "clear")
            .filter_map(|command| command["aliases"].as_array())
            .flatten();
        name == "clear" || aliases.any(|alias| alias == name)
    }

    /// Starts a turn with `text`. Claude repeats the message with `id` as its
    /// `uuid` when it takes it up.
    pub fn send(&self, id: &str, text: &str) -> Result<(), SendError> {
        let mut inner = self.shared.lock();
        if inner.exited || inner.ending.is_some() {
            return Err(SendError::Exited);
        }
        // Background work that waits for an approval is no turn.
        if inner.in_turn() {
            return Err(SendError::Busy);
        }
        self.shared.write(&json!({
            "type": "user",
            "uuid": id,
            "session_id": inner.status.agent_session,
            "parent_tool_use_id": null,
            "message": { "role": "user", "content": text },
        }));
        inner.pending = Some(id.into());
        inner.status.last_error = None;
        self.shared.publish(&mut inner);
        Ok(())
    }

    /// Answers the approval or question of Claude's request `ask`. The first
    /// answer wins.
    pub fn answer(&self, ask: &str, answer: &Answer) -> Result<(), AnswerError> {
        let mut inner = self.shared.lock();
        let open = inner.asks.get(ask).ok_or(AnswerError::Gone)?;
        let response = open.response(answer).ok_or(AnswerError::Invalid)?;
        inner.asks.remove(ask);
        self.shared.respond(json!({
            "subtype": "success", "request_id": ask, "response": response,
        }));
        self.shared.publish(&mut inner);
        Ok(())
    }

    /// Stops the turn and drops what is queued. Work in the background goes on,
    /// unless Claude doesn't react and has to be ended.
    pub async fn stop(&self) -> Stopped {
        let interrupt = json!({ "subtype": "interrupt", "cancel_queued": true });
        let answer = self.shared.request(interrupt);
        match tokio::time::timeout(self.timing.interrupt, answer).await {
            Ok(Ok(_)) => Stopped::Interrupted,
            _ => {
                self.end_because(Some("Claude did not react to the stop".into()))
                    .await;
                Stopped::Ended
            }
        }
    }

    /// Applies the user's choices from the next request to the model on.
    pub async fn configure(&self, settings: &Settings) -> Result<(), String> {
        // Each on its own, so that one that is refused doesn't cost the others.
        let model = json!({ "subtype": "set_model", "model": settings.model });
        let model = self.shared.request(model).await;
        let effort = self.set_effort(settings.effort.as_deref()).await;
        let mode = match &settings.permission_mode {
            Some(mode) => self.set_mode(mode).await,
            None => Ok(()),
        };
        model.map(drop).and(effort).and(mode)
    }

    async fn set_effort(&self, effort: Option<&str>) -> Result<(), String> {
        // Claude accepts one it doesn't know without a word.
        if let Some(effort) = effort.filter(|effort| !self.options().has_effort(effort)) {
            return Err(format!("Claude has no effort level {effort:?}"));
        }
        let settings = json!({ "effortLevel": effort });
        let request = json!({ "subtype": "apply_flag_settings", "settings": settings });
        self.shared.request(request).await.map(drop)
    }

    async fn set_mode(&self, mode: &str) -> Result<(), String> {
        if !is_offered(mode) {
            return Err(format!("the permission mode {mode:?} is not offered"));
        }
        let request = json!({ "subtype": "set_permission_mode", "mode": mode });
        self.shared.request(request).await.map(drop)
    }

    /// Ends the process and everything it started, background work included.
    pub async fn end(&self) {
        self.end_because(None).await;
    }

    async fn end_because(&self, error: Option<String>) {
        {
            let mut inner = self.shared.lock();
            // Decided now: a late `idle` doesn't make the turn complete.
            let cut = inner.in_turn();
            inner.ending.get_or_insert(Exit { cut, error });
        }
        let (process, grace) = (self.process.clone(), self.timing.grace);
        let _ = tokio::task::spawn_blocking(move || end_tree(&process, grace)).await;
        let _ = self.exited.clone().wait_for(|exited| *exited).await;
    }
}

impl Options {
    /// The effort levels of all models together.
    pub fn efforts(&self) -> Vec<String> {
        let mut efforts = Vec::new();
        let models = self.models.as_array().into_iter().flatten();
        let levels = models
            .filter_map(|model| model["supportedEffortLevels"].as_array())
            .flatten()
            .filter_map(Value::as_str);
        for level in levels {
            if !efforts.iter().any(|known| known == level) {
                efforts.push(level.to_string());
            }
        }
        efforts
    }

    fn has_effort(&self, effort: &str) -> bool {
        self.efforts().iter().any(|level| level == effort)
    }
}

/// Only known noise is dropped, so a new kind of message is stored.
pub fn fate(message: &Value) -> Fate {
    match (message["type"].as_str(), message["subtype"].as_str()) {
        (Some("stream_event"), _) => {
            let delta = &message["event"]["delta"];
            let text = delta["text"].is_string() || delta["thinking"].is_string();
            // A sub-agent's own text is shown nowhere.
            if text && message["parent_tool_use_id"].is_null() {
                Fate::Live
            } else {
                Fate::Dropped
            }
        }
        (Some("command_lifecycle" | "rate_limit_event"), _)
        | (Some("system"), Some("init" | "commands_changed" | "thinking_tokens")) => Fate::Dropped,
        _ => Fate::Stored,
    }
}

impl Ask {
    /// The answer in Claude's form, or `None` when it doesn't fit.
    fn response(&self, answer: &Answer) -> Option<Value> {
        let allow = |input: &Value| json!({ "behavior": "allow", "updatedInput": input });
        Some(match answer {
            Answer::Allow { mode: None } => allow(&self.input),
            Answer::Allow { mode: Some(mode) } => {
                if !is_offered(mode) {
                    return None;
                }
                let mut response = allow(&self.input);
                response["updatedPermissions"] =
                    json!([{ "type": "setMode", "mode": mode, "destination": "session" }]);
                response
            }
            // Claude can ignore a refusal that doesn't say whose it is.
            Answer::Deny { message } => {
                let message = match message.as_deref().map(str::trim) {
                    None | Some("") => "The user refused this.".into(),
                    Some(message) => format!("The user refused this and said: {message}"),
                };
                json!({ "behavior": "deny", "message": message })
            }
            Answer::Answers { answers } => {
                if !self.question || !self.input.is_object() {
                    return None;
                }
                let mut input = self.input.clone();
                input["answers"] = answers
                    .iter()
                    .map(|(question, chosen)| {
                        let chosen = match chosen.as_slice() {
                            [one] => json!(one),
                            many => json!(many),
                        };
                        (question.clone(), chosen)
                    })
                    .collect();
                allow(&input)
            }
        })
    }
}

impl Inner {
    fn stderr_text(&self) -> Option<String> {
        let lines = Vec::from(self.stderr.clone()).join("\n");
        (!lines.is_empty()).then_some(lines)
    }

    fn in_turn(&self) -> bool {
        self.running || self.pending.is_some()
    }

    fn state(&self) -> State {
        // A sub-agent in the background can ask while no turn runs.
        if !self.asks.is_empty() {
            State::Waiting
        } else if self.in_turn() {
            State::Busy
        } else {
            State::Idle
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn write(&self, message: &Value) {
        // Fails only once Claude is gone, which everyone learns from the exit.
        let _ = self.input.send(format!("{message}\n"));
    }

    fn respond(&self, response: Value) {
        self.write(&json!({ "type": "control_response", "response": response }));
    }

    /// Asks Claude something and waits for the answer, for as long as it lives.
    async fn request(&self, request: Value) -> Result<Value, String> {
        let id = uuid::Uuid::new_v4().to_string();
        let (sender, answer) = oneshot::channel();
        {
            let mut inner = self.lock();
            if inner.exited {
                return Err("Claude has exited".into());
            }
            inner.requests.insert(id.clone(), sender);
            self.write(&json!({ "type": "control_request", "request_id": id, "request": request }));
        }
        answer
            .await
            .unwrap_or_else(|_| Err("Claude has exited".into()))
    }

    fn update(&self, change: impl FnOnce(&mut Inner)) {
        let mut inner = self.lock();
        change(&mut inner);
        self.publish(&mut inner);
    }

    fn publish(&self, inner: &mut Inner) {
        inner.status.state = inner.state();
        inner.status.in_turn = inner.in_turn();
        inner.status.question =
            !inner.asks.is_empty() && inner.asks.values().all(|ask| ask.question);
        // Sent under the lock, so that the last one sent is the current one.
        let _ = self.events.send(Event::Status(inner.status.clone()));
    }

    /// Follows the process to its end.
    async fn run(self: Arc<Self>, mut child: Child, exit: watch::Sender<bool>) {
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let (out, err) = (self.clone(), self.clone());
        let output = async {
            tokio::join!(
                read_lines(stdout, |line| out.message(line)),
                read_lines(stderr, |line| err.stderr(line)),
            )
        };
        tokio::pin!(output);
        let status = tokio::select! {
            status = child.wait() => {
                let _ = tokio::time::timeout(DRAIN, &mut output).await;
                status
            }
            _ = &mut output => child.wait().await,
        };
        let mut inner = self.lock();
        inner.exited = true;
        inner.asks.clear();
        inner.requests.clear();
        let ended = inner.ending.take().unwrap_or_else(|| Exit {
            cut: inner.in_turn(),
            error: Some(match (inner.stderr_text(), status) {
                (Some(stderr), _) => stderr,
                (None, Ok(status)) => format!("claude ended with {status}"),
                (None, Err(error)) => format!("claude ended: {error}"),
            }),
        });
        let _ = self.events.send(Event::Exited(ended));
        drop(inner);
        let _ = exit.send(true);
    }

    fn stderr(self: &Arc<Self>, line: &[u8]) {
        let line = String::from_utf8_lossy(line).trim().to_string();
        if line.is_empty() {
            return;
        }
        let mut inner = self.lock();
        if inner.stderr.len() == STDERR_LINES {
            inner.stderr.pop_front();
        }
        inner.stderr.push_back(line.clone());
        let _ = self.events.send(Event::Notice(line));
    }

    fn message(self: &Arc<Self>, line: &[u8]) {
        let Ok(mut message) = serde_json::from_slice::<Value>(line) else {
            tracing::debug!("claude printed a line that is not JSON");
            return;
        };
        let mut inner = self.lock();
        if message["type"] == "control_response" {
            let response = &mut message["response"];
            let id = response["request_id"].as_str().unwrap_or_default();
            if let Some(sender) = inner.requests.remove(id) {
                let _ = sender.send(if response["subtype"] == "success" {
                    Ok(response["response"].take())
                } else {
                    let error = response["error"].as_str();
                    Err(error.unwrap_or("Claude refused the request").into())
                });
            }
            return;
        }
        let was_in_turn = inner.in_turn();
        let before = inner.status.clone();
        self.observe(&mut inner, &message);
        let _ = self.events.send(Event::Message(message));
        let turned = inner.in_turn() != before.in_turn;
        if turned || inner.state() != before.state || inner.status != before {
            self.publish(&mut inner);
        }
        if was_in_turn && !inner.in_turn() {
            tokio::spawn(self.clone().measure_context());
        }
    }

    fn observe(&self, inner: &mut Inner, message: &Value) {
        let text = |key: &str| message[key].as_str();
        match (text("type"), text("subtype")) {
            (Some("system"), Some("session_state_changed")) => {
                inner.running = text("state") != Some("idle");
            }
            (Some("system"), Some("background_tasks_changed")) => {
                inner.status.background = message["tasks"].as_array().map_or(0, Vec::len);
            }
            (Some("system"), subtype @ (Some("init") | Some("status"))) => {
                if let Some(mode) = text("permissionMode") {
                    inner.status.permission_mode = Some(mode.into());
                }
                if let (Some("init"), Some(id)) = (subtype, text("session_id")) {
                    inner.status.agent_session = id.into();
                }
            }
            (Some("system"), Some("commands_changed")) if message["commands"].is_array() => {
                inner.options.commands = message["commands"].clone();
                let _ = self.events.send(Event::Options(inner.options.clone()));
            }
            (Some("assistant"), _) => {
                if let Some(error) = text("error") {
                    let content = message["message"]["content"].as_array();
                    inner.status.last_error = Some(AgentError {
                        error: error.into(),
                        message: content
                            .and_then(|blocks| {
                                blocks.iter().find_map(|block| block["text"].as_str())
                            })
                            .map(String::from),
                    });
                }
            }
            (Some("command_lifecycle"), _) => {
                let taken_up = text("state") != Some("queued");
                if taken_up && inner.pending.as_deref() == text("command_uuid") {
                    inner.pending = None;
                }
            }
            (Some("user"), _) if message["isReplay"] == true => {
                if inner.pending.as_deref() == text("uuid") {
                    inner.pending = None;
                }
            }
            (Some("control_request"), _) => self.asked(inner, message),
            (Some("control_cancel_request"), _) => {
                inner.asks.remove(text("request_id").unwrap_or_default());
            }
            _ => {}
        }
    }

    fn asked(&self, inner: &mut Inner, message: &Value) {
        let Some(id) = message["request_id"].as_str() else {
            return;
        };
        let request = &message["request"];
        if request["subtype"] == "can_use_tool" {
            let ask = Ask {
                question: request["tool_name"] == "AskUserQuestion",
                input: request["input"].clone(),
            };
            inner.asks.insert(id.into(), ask);
            return;
        }
        // Claude waits for an answer to whatever it asks.
        self.respond(json!({
            "subtype": "error", "request_id": id, "error": "not supported",
        }));
    }

    async fn measure_context(self: Arc<Self>) {
        let request = json!({ "subtype": "get_context_usage", "detail": "summary" });
        let Ok(usage) = self.request(request).await else {
            return;
        };
        if let (Some(used), Some(max)) =
            (usage["totalTokens"].as_u64(), usage["maxTokens"].as_u64())
        {
            self.update(|inner| inner.status.context = Some(Context { used, max }));
        }
    }

    fn start_error(&self, error: &str) -> StartError {
        match self.lock().stderr_text() {
            Some(stderr) if stderr.contains("No conversation found") => StartError::NoConversation,
            Some(stderr) => StartError::Failed(stderr),
            None => StartError::Failed(format!("claude couldn't start: {error}")),
        }
    }
}

fn is_offered(mode: &str) -> bool {
    PERMISSION_MODES.iter().any(|offered| offered.value == mode)
}

/// `binary` with an agent terminal's env and the driver's own on top.
fn command(binary: &Path, setup: &AgentSetup) -> Command {
    let mut command = Command::new(binary);
    let env = setup.env.iter();
    command
        .env_clear()
        .envs(env.filter(|(key, _)| !PARENT_SESSION_VARS.contains(&key.as_str())))
        .envs(ENV.iter().copied());
    command
}

/// The version of `binary`, if it is new enough.
async fn version(binary: &Path, setup: &AgentSetup) -> Result<String, StartError> {
    let output = command(binary, setup)
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| StartError::Failed(format!("couldn't start claude: {error}")))?;
    let output = String::from_utf8_lossy(&output.stdout);
    let version = output.split_whitespace().next().unwrap_or_default();
    let mut numbers = version.split('.').map(|part| part.parse::<u32>().ok());
    let parsed = [(); 3].map(|()| numbers.next().flatten());
    let [Some(major), Some(minor), Some(patch)] = parsed else {
        return Err(StartError::Failed(
            "claude --version printed no version".into(),
        ));
    };
    if [major, minor, patch] < MIN_VERSION {
        let [major, minor, patch] = MIN_VERSION;
        return Err(StartError::TooOld(format!(
            "update Claude Code: this is {version}, and {major}.{minor}.{patch} or newer is needed"
        )));
    }
    Ok(version.into())
}

async fn write(mut stdin: ChildStdin, mut lines: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = lines.recv().await {
        if let Err(error) = stdin.write_all(line.as_bytes()).await {
            tracing::debug!(%error, "claude takes no more input");
            return;
        }
    }
}

async fn read_lines(reader: impl AsyncRead + Unpin, mut each: impl FnMut(&[u8])) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while let Ok(1..) = reader.read_until(b'\n', &mut line).await {
        each(&line);
        line.clear();
    }
}
