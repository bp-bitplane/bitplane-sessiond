//! The `adjutant` module: agent conversations without a terminal. It runs the
//! agent, stores what it says in one file per conversation, and streams that
//! file to clients. An extension: nothing here is part of the bitplane protocol.
//! Its methods, events and files call a conversation a `session`.

mod attachment;
pub mod claude;
mod log;

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use bitplane_protocol::agent::{Agent, AgentRunBy, AgentState, Tracking, WaitingReason};
use bitplane_protocol::{ErrorCode, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use self::attachment::Attachment;
use self::claude::{
    Answer, AnswerError, Claude, Conversation as Start, Event, Events, Exit, Fate, Options,
    PERMISSION_MODES, SendError, Settings, StartError, State as Doing, Status, Timing,
};
use self::log::{Author, Log};
use crate::env::EnvMap;
use crate::module::{
    AgentSetup, Availability, BoxFuture, Call, Connection, Launchers, Module, ModuleContext,
    OpenOrder, absolute, params,
};
use crate::process::{ProcessId, end_tree};
use crate::state_file::{Read, StateFile};
use crate::{job, pidfile};

const NAMESPACE: &str = "adjutant";
/// Where the module keeps its files, next to the versions' state dirs.
pub const DIR: &str = NAMESPACE;
/// Raised when a client of an older one would misread the module.
const CONTRACT: u32 = 1;
/// The outer code of the module's own errors.
const ERROR_CODE: &str = "ADJUTANT";
const KIND: &str = "claude";
const SESSIONS: StateFile<Saved> = StateFile::new("sessions", 1);
const MAX_NAME: usize = 80;
const MAX_NOTICES: usize = 20;
/// How long the lock is waited for: a fork elsewhere can hold a copy briefly.
const LOCK_WAIT: Duration = Duration::from_millis(500);

pub struct Adjutant {
    dir: PathBuf,
    timing: Timing,
    /// Held while the module runs: the daemon instances of other versions share
    /// `dir`.
    lock: Mutex<Option<File>>,
    shared: OnceLock<Arc<Shared>>,
}

struct Shared {
    dir: PathBuf,
    setup: AgentSetup,
    timing: Timing,
    launchers: Launchers,
    opened: OpenOrder,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The open ones, oldest first.
    conversations: Vec<Conversation>,
    /// The files of closed ones that an attachment is still behind in, by id.
    closed: Vec<(String, Log)>,
    attachments: Vec<Attachment>,
    last_attachment: u32,
    /// Who called `adjutant.watch`, by connection.
    watchers: HashMap<u64, Connection>,
    /// As last written to `sessions.json`.
    saved: Vec<Saved>,
    stopping: bool,
}

/// What the next daemon instance has to know of an open conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    id: String,
    kind: String,
    agent_session: String,
    root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Without the permission mode, which doesn't outlive the process.
    settings: Settings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process: Option<ProcessId>,
    /// It has had a message, so the agent has a conversation to resume.
    used: bool,
    turn: bool,
    created_at: u64,
    /// Its place among all tabs, terminals included.
    seq: u32,
    /// When it was opened or a turn last stopped being busy.
    last_active_at: u64,
}

struct Conversation {
    saved: Saved,
    log: Log,
    status: Status,
    options: Option<Options>,
    notices: Vec<String>,
    error: Option<Error>,
    running: Option<Running>,
    /// Not ready yet; whoever starts it reports its failure.
    starting: bool,
    closing: bool,
    /// The settings the running process has; `None` when that isn't certain.
    applied: Option<Settings>,
    /// Held to start the process, to send and to close: one at a time.
    turnstile: Arc<tokio::sync::Mutex<()>>,
    /// As watchers last got it.
    shown: Value,
    /// As the agent list has it.
    listed: Option<Agent>,
}

#[derive(Clone)]
struct Running {
    claude: Arc<Claude>,
    /// Set once all it said is stored.
    done: watch::Receiver<bool>,
}

/// Why a conversation's agent doesn't run, the same for every kind of agent.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Error {
    code: &'static str,
    message: String,
}

enum Failure {
    /// One of the protocol's errors.
    Rpc(RpcError),
    /// One of the module's own.
    Own(&'static str, String),
}

type Outcome = Result<Value, Failure>;

#[derive(Deserialize)]
struct OpenParams {
    root: String,
    plane: Option<String>,
    kind: String,
}

#[derive(Deserialize)]
struct SessionParams {
    session: String,
}

#[derive(Deserialize)]
struct SendParams {
    session: String,
    message: Message,
    #[serde(default)]
    settings: Settings,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    text: String,
}

#[derive(Deserialize)]
struct AnswerParams {
    session: String,
    ask: String,
    answer: Answer,
}

#[derive(Deserialize)]
struct AttachParams {
    session: String,
    #[serde(default)]
    after: u64,
}

#[derive(Deserialize)]
struct DetachParams {
    attachment: u32,
}

#[derive(Deserialize)]
struct AckParams {
    attachment: u32,
    n: u64,
}

impl Adjutant {
    /// Keeps its files in `dir`, which all versions of the instance share.
    pub fn module(dir: PathBuf) -> Arc<dyn Module> {
        Self::with_timing(dir, Timing::default())
    }

    pub fn with_timing(dir: PathBuf, timing: Timing) -> Arc<dyn Module> {
        Arc::new(Self {
            dir,
            timing,
            lock: Mutex::new(None),
            shared: OnceLock::new(),
        })
    }

    fn claim(&self) -> Result<File, String> {
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            match pidfile::try_lock(&self.dir.join("lock")) {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => return Err("another daemon instance runs it".into()),
                Err(error) => return Err(format!("{}: {error}", self.dir.display())),
            }
        }
    }
}

impl Module for Adjutant {
    fn namespace(&self) -> &'static str {
        NAMESPACE
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["agent"]
    }

    /// Available also without Claude Code: a conversation says why it can't run.
    fn probe(&self, _env: &EnvMap) -> Availability {
        let lock = match self.claim() {
            Ok(lock) => lock,
            Err(reason) => return Availability::Unavailable { reason },
        };
        if let Read::Newer(version) = SESSIONS.read(&sessions_file(&self.dir)) {
            let reason = format!(
                "its conversations were saved by a newer daemon version (format {version})"
            );
            return Availability::Unavailable { reason };
        }
        *self.lock.lock().unwrap() = Some(lock);
        Availability::Available {
            info: Some(json!({ "contract": CONTRACT })),
        }
    }

    fn start(&self, context: ModuleContext) {
        let shared = Arc::new(Shared {
            dir: self.dir.clone(),
            setup: context.claude,
            timing: self.timing,
            launchers: context.launchers,
            opened: context.opened,
            state: Mutex::default(),
        });
        shared.restore();
        let _ = self.shared.set(shared);
    }

    fn ready(&self) {
        if let Some(shared) = self.shared.get() {
            let mut state = shared.lock();
            for index in 0..state.conversations.len() {
                shared.publish(&mut state, index);
            }
        }
    }

    fn handle(&self, call: Call) -> BoxFuture<'_, Result<Value, RpcError>> {
        Box::pin(async move {
            let shared = self.shared.get().expect("started before any call");
            let reply = call.reply.clone();
            shared.handle(call).await.map_err(|failure| match failure {
                Failure::Rpc(error) => error,
                Failure::Own(code, message) => {
                    reply.refuse(ERROR_CODE, code, &message);
                    RpcError::new(RpcError::SERVER_ERROR, message)
                }
            })
        })
    }

    fn disconnected(&self, connection: u64) {
        if let Some(shared) = self.shared.get() {
            let mut state = shared.lock();
            state.watchers.remove(&connection);
            state
                .attachments
                .retain(|attachment| attachment.connection.id != connection);
            state.forget_closed();
        }
    }

    fn shutdown(&self, _restore: bool) {
        if let Some(shared) = self.shared.get() {
            shared.lock().stopping = true;
        }
    }

    fn finish(&self, restore: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(shared) = self.shared.get() {
                shared.finish(restore).await;
            }
            *self.lock.lock().unwrap() = None;
        })
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn log_file(&self, conversation: &str) -> PathBuf {
        self.dir.join(format!("{conversation}.jsonl"))
    }

    /// The conversations the last daemon instance had open, their agents not
    /// running yet. A turn it had running is cut, and what it left running is
    /// ended before anything else happens in the conversation.
    fn restore(self: &Arc<Self>) {
        let saved = match SESSIONS.read(&sessions_file(&self.dir)) {
            Read::Found(saved) => saved,
            Read::Missing | Read::Newer(_) => return,
            Read::Invalid(error) => {
                tracing::warn!(%error, "unreadable adjutant conversations; starting without them");
                return;
            }
        };
        let mut state = self.lock();
        for mut saved in saved {
            self.opened.restored(saved.seq);
            let turnstile = Arc::new(tokio::sync::Mutex::new(()));
            if let Some(process) = saved.process.clone() {
                let held = turnstile.clone().try_lock_owned().expect("just made");
                tokio::spawn(self.clone().end_leftover(saved.id.clone(), process, held));
            }
            let log = match Log::open(&self.log_file(&saved.id)) {
                Ok(log) => log,
                Err(error) => {
                    tracing::warn!(conversation = saved.id, %error, "couldn't open its file");
                    continue;
                }
            };
            let cut = std::mem::take(&mut saved.turn);
            state
                .conversations
                .push(Conversation::new(saved, log, turnstile));
            if cut {
                let index = state.conversations.len() - 1;
                state.append(index, Author::Daemon, &json!({ "type": "cut" }));
            }
        }
    }

    /// Ends a process the last daemon instance left. Until then `sessions.json`
    /// still names it, and `_turn` keeps the conversation from starting another.
    async fn end_leftover(
        self: Arc<Self>,
        id: String,
        process: ProcessId,
        _turn: tokio::sync::OwnedMutexGuard<()>,
    ) {
        let grace = self.timing.grace;
        let _ = tokio::task::spawn_blocking(move || end_tree(&process, grace)).await;
        let mut state = self.lock();
        if let Some(index) = state.find(&id) {
            state.conversations[index].saved.process = None;
            self.save(&mut state);
        }
    }

    async fn handle(self: &Arc<Self>, call: Call) -> Outcome {
        match call.method.strip_prefix("adjutant.").unwrap_or_default() {
            "watch" => Ok(self.watch(call)),
            "open" => self.open(params(call.params)?),
            "close" => self.close(params(call.params)?).await,
            "send" => self.send(params(call.params)?).await,
            "stop" => self.stop(params(call.params)?).await,
            "answer" => self.answer(params(call.params)?),
            "attach" => self.attach(call),
            "detach" => {
                let DetachParams { attachment } = params(call.params)?;
                let connection = call.connection.id;
                let mut state = self.lock();
                state
                    .attachments
                    .retain(|a| (a.id, a.connection.id) != (attachment, connection));
                state.forget_closed();
                Ok(json!({}))
            }
            "ack" => {
                self.ack(call.connection.id, params(call.params)?);
                Ok(Value::Null)
            }
            _ => Err(Failure::Rpc(RpcError::new(
                RpcError::METHOD_NOT_FOUND,
                format!("no method {}", call.method),
            ))),
        }
    }

    fn watch(&self, call: Call) -> Value {
        let mut state = self.lock();
        let conversations: Vec<Value> =
            state.conversations.iter().map(Conversation::info).collect();
        // Under the lock, so that every event comes after the reply.
        call.reply.send(Ok(json!({ "sessions": conversations })));
        state.watchers.insert(call.connection.id, call.connection);
        Value::Null
    }

    fn open(self: &Arc<Self>, params: OpenParams) -> Outcome {
        let OpenParams { root, plane, kind } = params;
        if !absolute(&root)?.is_dir() {
            return Err(Failure::Rpc(RpcError::protocol(
                ErrorCode::NotFound,
                format!("{root} is not a directory"),
                None,
            )));
        }
        if kind != KIND {
            return Err(invalid(format!("unknown agent kind {kind:?}")));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let log = Log::open(&self.log_file(&id)).map_err(|error| {
            let message = format!("couldn't create the conversation's file: {error}");
            Failure::Rpc(RpcError::new(RpcError::INTERNAL_ERROR, message))
        })?;
        let now = job::now_millis();
        let saved = Saved {
            id: id.clone(),
            kind,
            agent_session: uuid::Uuid::new_v4().to_string(),
            root,
            plane,
            name: None,
            settings: Settings::default(),
            process: None,
            used: false,
            turn: false,
            created_at: now,
            seq: self.opened.next(),
            last_active_at: now,
        };
        let mut state = self.lock();
        if state.stopping {
            return Err(stopping());
        }
        state
            .conversations
            .push(Conversation::new(saved, log, Arc::default()));
        let index = state.conversations.len() - 1;
        self.publish(&mut state, index);
        let info = state.conversations[index].info();
        drop(state);
        self.start_soon(id);
        Ok(json!({ "session": info }))
    }

    /// Ends the agent and only then releases the conversation, so that a
    /// terminal never resumes it while something still writes to it.
    async fn close(&self, SessionParams { session: id }: SessionParams) -> Outcome {
        let turnstile = {
            let mut state = self.lock();
            let index = state.find_open(&id)?;
            state.conversations[index].closing = true;
            state.conversations[index].turnstile.clone()
        };
        self.end(&id).await;
        let _turn = turnstile.lock().await;
        let mut state = self.lock();
        let Some(index) = state.find(&id) else {
            return Err(not_open(&id));
        };
        self.release(&mut state, index);
        self.save(&mut state);
        Ok(json!({}))
    }

    /// Unlists a conversation whose agent has ended. Its file stays, unless there
    /// is nothing in it.
    fn release(&self, state: &mut State, index: usize) {
        state.append(index, Author::Daemon, &json!({ "type": "closed" }));
        let conversation = state.conversations.remove(index);
        let agent = conversation.agent();
        let Conversation { saved, log, .. } = conversation;
        state.notify("adjutant.removed", json!({ "session": saved.id }));
        if saved.used {
            self.launchers.agent_changed(&Agent {
                run_by: None,
                state: AgentState::Exited,
                ..agent
            });
        } else {
            self.launchers.agent_removed(&saved.agent_session);
            let _ = std::fs::remove_file(self.log_file(&saved.id));
        }
        state.closed.push((saved.id, log));
        state.forget_closed();
    }

    async fn send(self: &Arc<Self>, params: SendParams) -> Outcome {
        let SendParams {
            session: id,
            message: Message { id: uuid, text },
            settings,
        } = params;
        let turnstile = {
            let state = self.lock();
            state.conversations[state.find_open(&id)?].turnstile.clone()
        };
        let _turn = turnstile.lock().await;
        loop {
            let running = self.running(&id).await?;
            if running.claude.refuses(&text) {
                let message = "this would leave the conversation; open a new one instead";
                return Err(Failure::Own("UNSUPPORTED_COMMAND", message.into()));
            }
            if running.claude.in_turn() {
                return Err(turn_running());
            }
            self.configure(&id, &running, &settings).await?;

            let sent = self.pass_on(&id, &running.claude, &uuid, &text)?;
            match sent {
                Ok(()) => return Ok(json!({})),
                Err(SendError::Busy) => return Err(turn_running()),
                // It ended just now; the message goes to the next one.
                Err(SendError::Exited) => running.finished().await,
            }
        }
    }

    /// Hands the message to the agent and stores it.
    fn pass_on(
        &self,
        id: &str,
        claude: &Claude,
        uuid: &str,
        text: &str,
    ) -> Result<Result<(), SendError>, Failure> {
        let mut state = self.lock();
        let index = state.find_open(id)?;
        let before = state.conversations[index].saved.clone();
        let saved = &mut state.conversations[index].saved;
        saved.used = true;
        saved.turn = true;
        if saved.name.is_none() {
            saved.name = name(text);
        }
        // First, so that a crash from here on is known to have cut a turn.
        self.save(&mut state);
        let sent = claude.send(uuid, text);
        if sent.is_ok() {
            let message = json!({ "type": "message", "id": uuid, "text": text });
            state.append(index, Author::Client, &message);
        } else {
            state.conversations[index].saved = before;
        }
        self.publish(&mut state, index);
        Ok(sent)
    }

    /// Applies what differs from the last time. A turn never runs with other
    /// settings than its message came with, so a refusal fails the message.
    async fn configure(
        &self,
        id: &str,
        running: &Running,
        settings: &Settings,
    ) -> Result<(), Failure> {
        let lasting = Settings {
            permission_mode: None,
            ..settings.clone()
        };
        let mode = {
            let state = self.lock();
            let conversation = &state.conversations[state.find_open(id)?];
            let actual = &conversation.status.permission_mode;
            let mode = settings.permission_mode.clone();
            let mode = mode.filter(|mode| Some(mode) != actual.as_ref());
            if mode.is_none() && conversation.applied.as_ref() == Some(&lasting) {
                return Ok(());
            }
            mode
        };
        let wanted = Settings {
            permission_mode: mode.clone(),
            ..lasting.clone()
        };
        let configured =
            tokio::time::timeout(self.timing.start, running.claude.configure(&wanted)).await;
        let configured =
            configured.unwrap_or_else(|_| Err("the agent didn't answer in time".into()));
        let mut state = self.lock();
        let index = state.find_open(id)?;
        let conversation = &mut state.conversations[index];
        conversation.applied = configured.is_ok().then(|| lasting.clone());
        configured.map_err(|error| Failure::Own("SETTINGS_REFUSED", error))?;
        conversation.saved.settings = lasting;
        if mode.is_some() {
            conversation.status.permission_mode = mode;
        }
        Ok(())
    }

    async fn stop(&self, SessionParams { session: id }: SessionParams) -> Outcome {
        let running = {
            let state = self.lock();
            let conversation = &state.conversations[state.find_open(&id)?];
            conversation
                .running
                .clone()
                .filter(|_| !conversation.starting)
        };
        if let Some(running) = running {
            running.claude.stop().await;
        }
        Ok(json!({}))
    }

    fn answer(&self, params: AnswerParams) -> Outcome {
        let AnswerParams {
            session,
            ask,
            answer,
        } = params;
        let mut state = self.lock();
        let index = state.find_open(&session)?;
        let gone = || Failure::Own("ASK_GONE", "it was answered or withdrawn already".into());
        let running = state.conversations[index]
            .running
            .as_ref()
            .ok_or_else(gone)?;
        match running.claude.answer(&ask, &answer) {
            Ok(()) => {
                let answered = json!({ "type": "answered", "ask": ask, "answer": answer });
                state.append(index, Author::Daemon, &answered);
                Ok(json!({}))
            }
            Err(AnswerError::Gone) => Err(gone()),
            Err(AnswerError::Invalid) => Err(invalid("the answer doesn't fit what was asked")),
        }
    }

    fn attach(self: &Arc<Self>, call: Call) -> Outcome {
        let AttachParams { session: id, after } = params(call.params)?;
        let mut state = self.lock();
        let index = state.find_open(&id)?;
        state.last_attachment += 1;
        let number = state.last_attachment;
        let conversation = &state.conversations[index];
        let last = conversation.log.last();
        let after = after.min(last);
        let mut attachment = Attachment::new(number, id.clone(), call.connection, after);
        // First, so that the events follow it.
        call.reply
            .send(Ok(json!({ "attachment": number, "last": last })));
        if let Some(options) = &conversation.options {
            send_options(&attachment, options);
        }
        let start = conversation.running.is_none()
            && conversation
                .error
                .as_ref()
                .is_none_or(|error| error.code != NO_CONVERSATION);
        if attachment.feed(&conversation.log) {
            state.attachments.push(attachment);
        }
        drop(state);
        if start {
            self.start_soon(id);
        }
        Ok(Value::Null)
    }

    fn ack(&self, connection: u64, AckParams { attachment, n }: AckParams) {
        let mut state = self.lock();
        let State {
            conversations,
            closed,
            attachments,
            ..
        } = &mut *state;
        let acked = attachments
            .iter_mut()
            .find(|a| (a.id, a.connection.id) == (attachment, connection));
        let Some(acked) = acked else {
            return;
        };
        acked.ack(n);
        let open = conversations.iter().map(|c| (&c.saved.id, &c.log));
        let mut logs = open.chain(closed.iter().map(|(id, log)| (id, log)));
        if let Some((_, log)) = logs.find(|(id, _)| **id == acked.conversation) {
            acked.feed(log);
        }
        state.forget_closed();
    }

    /// Starts the conversation's agent without anyone waiting for it.
    fn start_soon(self: &Arc<Self>, id: String) {
        let shared = self.clone();
        tokio::spawn(async move {
            let turnstile = {
                let state = shared.lock();
                let Ok(index) = state.find_open(&id) else {
                    return;
                };
                state.conversations[index].turnstile.clone()
            };
            let _turn = turnstile.lock().await;
            // A failure is shown on the conversation.
            let _ = shared.running(&id).await;
        });
    }

    /// The conversation's agent, started when it doesn't run. The caller holds
    /// the conversation's turnstile.
    async fn running(self: &Arc<Self>, id: &str) -> Result<Running, Failure> {
        let saved = {
            let state = self.lock();
            let conversation = &state.conversations[state.find_open(id)?];
            if let Some(running) = &conversation.running {
                return Ok(running.clone());
            }
            conversation.saved.clone()
        };
        let start = if saved.used {
            Start::Resume(saved.agent_session)
        } else {
            Start::New(saved.agent_session)
        };
        let root = Path::new(&saved.root);
        let spawned = if root.is_dir() {
            Claude::spawn(&self.setup, root, start, self.timing).await
        } else {
            let message = format!("{} is not a directory", saved.root);
            Err(StartError::Failed(message))
        };
        let (claude, events) = spawned.map_err(|error| self.not_started(id, error))?;
        let (done, finished) = watch::channel(false);
        let running = Running {
            claude: Arc::new(claude),
            done: finished,
        };
        let wanted = {
            let mut state = self.lock();
            let wanted = state.find_open(id);
            // Also when it was closed meanwhile: it is ended below.
            if let Some(index) = state.find(id) {
                let conversation = &mut state.conversations[index];
                conversation.saved.process = Some(running.claude.process().clone());
                conversation.running = Some(running.clone());
                conversation.starting = true;
                conversation.applied = None;
                conversation.error = None;
                conversation.notices.clear();
                let version = running.claude.version();
                let spawn = json!({ "type": "spawn", "kind": saved.kind, "version": version });
                state.append(index, Author::Daemon, &spawn);
                self.publish(&mut state, index);
            }
            wanted
        };
        tokio::spawn(self.clone().follow(id.to_string(), events, done));
        if let Err(failure) = wanted {
            running.end().await;
            return Err(failure);
        }
        if let Err(error) = running.claude.ready(&saved.settings).await {
            running.finished().await;
            return Err(self.not_started(id, error));
        }
        let mut state = self.lock();
        let index = state.find_open(id)?;
        let conversation = &mut state.conversations[index];
        conversation.starting = false;
        if conversation.running.is_none() {
            drop(state);
            let error = StartError::Failed("the agent ended right after its start".into());
            return Err(self.not_started(id, error));
        }
        Ok(running)
    }

    /// Shows on the conversation why its agent doesn't run.
    fn not_started(&self, id: &str, error: StartError) -> Failure {
        let (code, message) = match error {
            StartError::NoConversation => {
                let message = "the agent no longer has this conversation";
                (NO_CONVERSATION, message.to_string())
            }
            StartError::TooOld(message) => ("AGENT_TOO_OLD", message),
            StartError::Failed(message) => ("FAILED", message),
        };
        let mut state = self.lock();
        // Closed or shut down meanwhile, which is why it didn't start.
        if let Err(failure) = state.find_open(id) {
            return failure;
        }
        if let Some(index) = state.find(id) {
            let conversation = &mut state.conversations[index];
            conversation.starting = false;
            conversation.error = Some(Error {
                code,
                message: message.clone(),
            });
            self.publish(&mut state, index);
        }
        Failure::Own(code, message)
    }

    /// Stores and passes on what the agent does, until it has ended.
    async fn follow(self: Arc<Self>, id: String, mut events: Events, done: watch::Sender<bool>) {
        while let Some(event) = events.recv().await {
            let last = matches!(event, Event::Exited(_));
            let mut state = self.lock();
            if let Some(index) = state.find(&id) {
                self.happened(&mut state, index, event);
            }
            if last {
                break;
            }
        }
        let _ = done.send(true);
    }

    fn happened(&self, state: &mut State, index: usize, event: Event) {
        let conversation = &mut state.conversations[index];
        match event {
            Event::Message(message) => match claude::fate(&message) {
                Fate::Stored => state.append(index, Author::Agent, &message),
                Fate::Live => state.live(index, &message),
                Fate::Dropped => {}
            },
            Event::Status(status) => {
                if conversation.status.state == Doing::Busy && status.state != Doing::Busy {
                    conversation.saved.last_active_at = job::now_millis();
                }
                conversation.saved.turn = status.in_turn;
                conversation.saved.agent_session = status.agent_session.clone();
                conversation.status = status;
                self.publish(state, index);
            }
            Event::Notice(notice) => {
                conversation.notice(notice);
                self.publish(state, index);
            }
            Event::Options(options) => {
                let id = &conversation.saved.id;
                for attachment in state.attachments.iter().filter(|a| a.conversation == *id) {
                    send_options(attachment, &options);
                }
                conversation.options = Some(options);
            }
            Event::Exited(Exit { cut, error }) => {
                conversation.running = None;
                conversation.applied = None;
                conversation.saved.process = None;
                conversation.saved.turn = false;
                conversation.status = Status {
                    agent_session: conversation.saved.agent_session.clone(),
                    context: conversation.status.context,
                    last_error: conversation.status.last_error.take(),
                    ..Status::default()
                };
                if !conversation.starting {
                    conversation.error = error.map(|message| Error {
                        code: "FAILED",
                        message,
                    });
                }
                if cut {
                    state.append(index, Author::Daemon, &json!({ "type": "cut" }));
                }
                self.publish(state, index);
            }
        }
    }

    /// Ends the conversation's agent, if it runs, and stores its last words.
    async fn end(&self, id: &str) {
        let running = {
            let state = self.lock();
            state
                .find(id)
                .and_then(|index| state.conversations[index].running.clone())
        };
        if let Some(running) = running {
            running.end().await;
        }
    }

    /// Ends every agent. With `restore` the conversations are left for the next
    /// daemon instance, else they are closed.
    async fn finish(self: &Arc<Self>, restore: bool) {
        let conversations: Vec<_> = {
            let state = self.lock();
            let conversations = state.conversations.iter();
            conversations
                .map(|conversation| {
                    (
                        conversation.saved.id.clone(),
                        conversation.turnstile.clone(),
                    )
                })
                .collect()
        };
        let mut ending = tokio::task::JoinSet::new();
        for (id, turnstile) in conversations {
            let shared = self.clone();
            ending.spawn(async move {
                shared.end(&id).await;
                // One that was starting sees that the daemon stops, and ends.
                let _ = tokio::time::timeout(shared.timing.grace * 2, turnstile.lock()).await;
            });
        }
        while ending.join_next().await.is_some() {}
        let mut state = self.lock();
        if !restore {
            while !state.conversations.is_empty() {
                self.release(&mut state, 0);
            }
        }
        self.save(&mut state);
    }

    /// Tells watchers and the agent list about the conversation as it is now, and
    /// saves what a restart needs. Nothing happens when nothing changed.
    fn publish(&self, state: &mut State, index: usize) {
        let conversation = &mut state.conversations[index];
        let agent = conversation.agent();
        if conversation.listed.as_ref() != Some(&agent) {
            if let Some(before) = &conversation.listed
                && before.agent_session != agent.agent_session
            {
                self.launchers.agent_removed(&before.agent_session);
            }
            self.launchers.agent_changed(&agent);
            conversation.listed = Some(agent);
        }
        let info = conversation.info();
        if conversation.shown != info {
            conversation.shown = info.clone();
            state.notify("adjutant.changed", json!({ "session": info }));
        }
        self.save(state);
    }

    fn save(&self, state: &mut State) {
        let conversations = state.conversations.iter();
        let saved: Vec<Saved> = conversations
            .map(|conversation| conversation.saved.clone())
            .collect();
        if saved == state.saved {
            return;
        }
        match SESSIONS.write(&sessions_file(&self.dir), &saved) {
            Ok(()) => state.saved = saved,
            Err(error) => tracing::warn!(%error, "couldn't save the adjutant conversations"),
        }
    }
}

impl State {
    fn find(&self, id: &str) -> Option<usize> {
        self.conversations
            .iter()
            .position(|conversation| conversation.saved.id == id)
    }

    /// The conversation, for a client's call: not once it is being closed.
    fn find_open(&self, id: &str) -> Result<usize, Failure> {
        if self.stopping {
            return Err(stopping());
        }
        self.find(id)
            .filter(|&index| !self.conversations[index].closing)
            .ok_or_else(|| not_open(id))
    }

    /// Stores a record and sends it to who is attached.
    fn append(&mut self, index: usize, from: Author, m: &Value) {
        let conversation = &mut self.conversations[index];
        if let Err(error) = conversation.log.append(from, m) {
            tracing::error!(conversation = conversation.saved.id, %error, "couldn't store a record");
            conversation.notice(format!("A message couldn't be stored: {error}"));
            return;
        }
        let Conversation { saved, log, .. } = conversation;
        self.attachments
            .retain_mut(|attachment| attachment.conversation != saved.id || attachment.feed(log));
    }

    /// Drops the attachments that have all of a closed conversation, and the
    /// files that no attachment needs any more.
    fn forget_closed(&mut self) {
        let Self {
            closed,
            attachments,
            ..
        } = self;
        closed.retain(|(id, log)| {
            attachments.retain(|a| a.conversation != *id || a.is_behind(log));
            attachments.iter().any(|a| a.conversation == *id)
        });
    }

    fn live(&mut self, index: usize, m: &Value) {
        let record = log::line(Author::Agent, m);
        let Conversation { saved, log, .. } = &self.conversations[index];
        let attachments = self.attachments.iter_mut();
        for attachment in attachments.filter(|a| a.conversation == saved.id) {
            attachment.live(&record, log);
        }
    }

    /// Sends an event to who watches. A watcher whose connection is gone is
    /// dropped: its call can come after `disconnected`.
    fn notify(&mut self, method: &str, params: Value) {
        let event = bitplane_protocol::Notification::new(method, Some(params));
        let bytes = serde_json::to_vec(&event).expect("protocol messages serialize");
        self.watchers.retain(|_, watcher| {
            let frame = bitplane_protocol::Frame::Json(bytes.clone());
            watcher.frames.send(frame).is_ok()
        });
    }
}

impl Conversation {
    fn new(saved: Saved, log: Log, turnstile: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            status: Status {
                agent_session: saved.agent_session.clone(),
                ..Status::default()
            },
            saved,
            log,
            options: None,
            notices: Vec::new(),
            error: None,
            running: None,
            starting: false,
            closing: false,
            applied: None,
            turnstile,
            shown: Value::Null,
            listed: None,
        }
    }

    fn notice(&mut self, notice: String) {
        if !self.notices.contains(&notice) && self.notices.len() < MAX_NOTICES {
            self.notices.push(notice);
        }
    }

    /// As clients see it.
    fn info(&self) -> Value {
        let Self { saved, status, .. } = self;
        let settings = Settings {
            permission_mode: status.permission_mode.clone(),
            ..saved.settings.clone()
        };
        let mut info = json!({
            "id": saved.id,
            "kind": saved.kind,
            "agentSession": saved.agent_session,
            "root": saved.root,
            "name": saved.name,
            "createdAt": saved.created_at,
            "seq": saved.seq,
            "lastActiveAt": saved.last_active_at,
            "state": match status.state {
                Doing::Idle => "idle",
                Doing::Busy => "busy",
                Doing::Waiting => "waiting",
            },
            "background": status.background,
            "settings": settings,
            "notices": self.notices,
        });
        if let Some(plane) = &saved.plane {
            info["plane"] = json!(plane);
        }
        if let Some(context) = &status.context {
            info["context"] = json!(context);
        }
        if let Some(error) = &self.error {
            info["error"] = json!(error);
        }
        info
    }

    fn agent(&self) -> Agent {
        let Self { saved, status, .. } = self;
        Agent {
            kind: saved.kind.clone(),
            agent_session: saved.agent_session.clone(),
            session: None,
            run_by: Some(AgentRunBy {
                module: NAMESPACE.into(),
                id: saved.id.clone(),
            }),
            cwd: saved.root.clone(),
            name: saved.name.clone(),
            state: match status.state {
                Doing::Idle => AgentState::Idle,
                Doing::Busy => AgentState::Busy,
                Doing::Waiting if status.question => AgentState::Waiting {
                    reason: WaitingReason::Input,
                },
                Doing::Waiting => AgentState::Waiting {
                    reason: WaitingReason::Permission,
                },
            },
            last_error: status.last_error.clone(),
            tracking: Tracking::Module,
        }
    }
}

impl Running {
    async fn end(&self) {
        self.claude.end().await;
        self.finished().await;
    }

    async fn finished(&self) {
        let _ = self.done.clone().wait_for(|done| *done).await;
    }
}

impl From<RpcError> for Failure {
    fn from(error: RpcError) -> Self {
        Failure::Rpc(error)
    }
}

const NO_CONVERSATION: &str = "NO_CONVERSATION";

fn not_open(id: &str) -> Failure {
    Failure::Own("UNKNOWN_SESSION", format!("no open conversation {id}"))
}

fn turn_running() -> Failure {
    Failure::Own("TURN_RUNNING", "a turn is running".into())
}

fn stopping() -> Failure {
    let message = "the daemon is shutting down";
    Failure::Rpc(RpcError::new(RpcError::INTERNAL_ERROR, message))
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::Rpc(RpcError::new(RpcError::INVALID_PARAMS, message))
}

fn sessions_file(dir: &Path) -> PathBuf {
    dir.join("sessions.json")
}

/// The start of the first message.
fn name(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut name: String = line.chars().take(MAX_NAME).collect();
    if name.len() < line.len() {
        name.push('…');
    }
    Some(name)
}

fn send_options(attachment: &Attachment, options: &Options) {
    let params = json!({
        "attachment": attachment.id,
        "models": options.models,
        "efforts": options.efforts(),
        "permissionModes": PERMISSION_MODES,
        "commands": options.commands,
    });
    attachment.send("adjutant.options", &params.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watcher_whose_connection_is_gone_is_dropped() {
        let mut state = State::default();
        let (frames, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (gone, _) = tokio::sync::mpsc::unbounded_channel();
        for (id, frames) in [(1, frames), (2, gone)] {
            let client = None;
            state.watchers.insert(id, Connection { id, frames, client });
        }

        state.notify("adjutant.removed", json!({ "session": "s1" }));

        assert!(events.try_recv().is_ok());
        assert_eq!(state.watchers.keys().collect::<Vec<_>>(), [&1]);
    }
}
