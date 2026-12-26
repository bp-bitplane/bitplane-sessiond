//! The Claude driver against the `claude` on `PATH`, signed in as you. Run it
//! by hand for each new Claude version; it costs a few cents:
//!
//! `scripts/build-env.sh cargo test --test claude_live -- --ignored`

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bitplane_sessiond::adjutant::claude::{
    Answer, Claude, Conversation, Event, Events, Settings, StartError, State, Stopped, Timing,
};
use bitplane_sessiond::module::AgentSetup;
use bitplane_sessiond::process::{ProcessId, end_tree};
use serde_json::{Value, json};

struct Live {
    claude: Claude,
    events: Events,
}

/// A project of its own, and the agent session id for its conversation.
struct Project {
    dir: tempfile::TempDir,
    id: String,
}

impl Project {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            id: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    async fn open(&self, conversation: Conversation) -> Result<Live, StartError> {
        let setup = AgentSetup {
            env: Arc::new(std::env::vars().collect()),
            command: None,
        };
        let settings = Settings {
            model: Some("haiku".into()),
            ..Settings::default()
        };
        let cwd = self.dir.path();
        let (claude, events) =
            Claude::start(&setup, cwd, conversation, &settings, Timing::default()).await?;
        Ok(Live { claude, events })
    }

    async fn start(&self) -> Live {
        self.open(Conversation::New(self.id.clone())).await.unwrap()
    }

    async fn resume(&self) -> Live {
        let conversation = Conversation::Resume(self.id.clone());
        self.open(conversation).await.unwrap()
    }
}

/// A failed test leaves no Claude behind.
impl Drop for Live {
    fn drop(&mut self) {
        end_tree(self.claude.process(), Duration::from_secs(5));
    }
}

impl Live {
    /// Starts a turn. The events from before it are dropped unread.
    fn say(&mut self, text: &str) {
        while self.events.try_recv().is_ok() {}
        let id = uuid::Uuid::new_v4().to_string();
        self.claude.send(&id, text).unwrap();
    }

    /// The next event `pick` takes.
    async fn next<T>(&mut self, pick: impl Fn(&Event) -> Option<T>) -> T {
        let picked = async {
            loop {
                let event = self.events.recv().await.expect("the driver is gone");
                if let Some(picked) = pick(&event) {
                    return picked;
                }
                assert!(!matches!(event, Event::Exited(_)), "{event:?}");
            }
        };
        tokio::time::timeout(Duration::from_secs(120), picked)
            .await
            .expect("Claude took too long")
    }

    async fn message(&mut self, pick: impl Fn(&Value) -> bool) -> Value {
        self.next(|event| match event {
            Event::Message(message) if pick(message) => Some(message.clone()),
            _ => None,
        })
        .await
    }

    /// The next approval or question: its id and Claude's request.
    async fn ask(&mut self) -> (String, Value) {
        let ask = self.message(|m| m["request"]["subtype"] == "can_use_tool");
        let ask = ask.await;
        let id = ask["request_id"].as_str().unwrap().to_string();
        (id, ask["request"].clone())
    }

    async fn result(&mut self) -> Value {
        self.message(|m| m["type"] == "result").await
    }

    async fn idle(&mut self) {
        self.next(|event| match event {
            Event::Status(status) if status.state == State::Idle => Some(()),
            _ => None,
        })
        .await;
    }

    async fn reply(&mut self, text: &str) -> String {
        self.say(text);
        let result = self.result().await;
        self.idle().await;
        result["result"].as_str().unwrap_or_default().to_string()
    }

    /// Runs `command` in the foreground until its process exists.
    async fn run_command(&mut self, command: &str) -> ProcessId {
        self.say(&format!(
            "Run exactly this Bash command in the foreground, with no other tool: {command}"
        ));
        for _ in 0..600 {
            let found = std::process::Command::new("pgrep")
                .args(["-n", "-f", &format!("^{command}$")])
                .output()
                .unwrap();
            if let Ok(pid) = String::from_utf8_lossy(&found.stdout).trim().parse() {
                return ProcessId::of(pid).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{command} never ran");
    }
}

fn allow() -> Answer {
    Answer::Allow { mode: None }
}

fn deny(message: &str) -> Answer {
    Answer::Deny {
        message: Some(message.into()),
    }
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn an_approval_blocks_until_it_is_answered() {
    let project = Project::new();
    let mut live = project.start().await;

    live.say("Run the Bash command `touch allowed.txt`, and then, whatever happened, `touch denied.txt`. Two separate calls.");
    let (first, _) = live.ask().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!project.path("allowed.txt").exists());
    live.claude.answer(&first, &allow()).unwrap();
    let (second, _) = live.ask().await;
    let answer = deny("not this one, just finish");
    live.claude.answer(&second, &answer).unwrap();
    live.idle().await;

    assert!(project.path("allowed.txt").exists());
    assert!(!project.path("denied.txt").exists());
    let context = live.next(|event| match event {
        Event::Status(status) => status.context,
        _ => None,
    });
    let context = context.await;
    assert!(context.used > 0 && context.used < context.max);
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn a_question_is_answered() {
    let project = Project::new();
    let mut live = project.start().await;

    live.say("Use the AskUserQuestion tool once: which language (English, Czech), and which extras (Titles, Emoji, Time; multiSelect true). ");
    let (ask, request) = live.ask().await;
    let questions = request["input"]["questions"].as_array().unwrap();
    let text = |index: usize| questions[index]["question"].as_str().unwrap();
    let answers = json!({ text(0): ["Czech"], text(1): ["Titles", "Emoji"] });
    let answer = json!({ "type": "answers", "answers": answers });
    let answer: Answer = serde_json::from_value(answer).unwrap();
    live.claude.answer(&ask, &answer).unwrap();
    let taken = live.message(|m| m["tool_use_result"]["answers"].is_object());
    let taken = taken.await["tool_use_result"]["answers"].to_string();

    for word in ["Czech", "Titles", "Emoji"] {
        assert!(taken.contains(word), "{taken}");
    }
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn a_plan_is_revised_and_then_approved_with_a_mode() {
    let project = Project::new();
    let mut live = project.start().await;
    let settings = Settings {
        model: Some("haiku".into()),
        permission_mode: Some("plan".into()),
        ..Settings::default()
    };
    live.claude.configure(&settings).await.unwrap();

    live.say("Plan to write the word one into plan.txt with the Write tool. Don't explore or ask, present the plan right away.");
    let plan = |request: &Value| request["tool_name"] == "ExitPlanMode";
    let (first, request) = live.ask().await;
    assert!(plan(&request), "{request}");
    let answer = deny("write the word BANANA instead");
    live.claude.answer(&first, &answer).unwrap();
    let (second, request) = live.ask().await;
    assert!(plan(&request), "{request}");
    assert!(request["input"]["plan"].to_string().contains("BANANA"));
    let answer = Answer::Allow {
        mode: Some("acceptEdits".into()),
    };
    live.claude.answer(&second, &answer).unwrap();
    let mode = live.next(|event| match event {
        Event::Status(status) if status.state == State::Idle => status.permission_mode.clone(),
        Event::Message(message) => {
            assert_ne!(message["request"]["subtype"], "can_use_tool", "{message}");
            None
        }
        _ => None,
    });

    assert_eq!(mode.await, "acceptEdits");
    let written = std::fs::read_to_string(project.path("plan.txt")).unwrap();
    assert!(written.contains("BANANA"));
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn stop_ends_a_command_and_the_conversation_goes_on() {
    let project = Project::new();
    let mut live = project.start().await;
    let command = live.run_command("sleep 301").await;

    assert_eq!(live.claude.stop().await, Stopped::Interrupted);
    live.idle().await;

    // Claude is idle a moment before the command is gone.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!command.is_alive());
    assert!(live.reply("Reply PONG.").await.contains("PONG"));
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn stop_withdraws_an_open_approval() {
    let project = Project::new();
    let mut live = project.start().await;
    live.say("Run the Bash command `touch late.txt`.");
    let (ask, _) = live.ask().await;

    assert_eq!(live.claude.stop().await, Stopped::Interrupted);
    live.idle().await;

    assert!(live.claude.answer(&ask, &allow()).is_err());
    assert!(!project.path("late.txt").exists());
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn a_background_sub_agent_blocks_no_message_and_survives_a_stop() {
    let project = Project::new();
    let mut live = project.start().await;
    live.say("Use the Agent tool with run_in_background true and subagent_type general-purpose, with this prompt: 'Run the Bash command `sleep 20 && echo over` in the foreground, then reply SUBDONE'. Then reply LAUNCHED and end your turn.");
    live.result().await;
    live.idle().await;

    live.say("Count from 1 to 300 in words, without tools.");
    live.message(|m| m["type"] == "stream_event").await;
    assert_eq!(live.claude.stop().await, Stopped::Interrupted);
    let background = live.next(|event| match event {
        Event::Status(status) if status.state == State::Idle => Some(status.background),
        _ => None,
    });
    assert_eq!(background.await, 1);

    // The sub-agent asks for its command, or it runs without: both are fine.
    loop {
        let message = live
            .message(|m| {
                m["request"]["subtype"] == "can_use_tool"
                    || (m["subtype"] == "task_notification"
                        && m["summary"].to_string().contains("SUBDONE"))
            })
            .await;
        let Some(ask) = message["request_id"].as_str() else {
            assert_eq!(message["status"], "completed");
            break;
        };
        live.claude.answer(ask, &allow()).unwrap();
    }
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn a_conversation_goes_on_in_a_new_process() {
    let project = Project::new();
    let mut live = project.start().await;
    live.reply("Remember the code word MARMALADE. Reply OK.")
        .await;
    live.claude.end().await;

    let mut live = project.resume().await;
    let reply = live.reply("What is the code word?").await;
    assert!(reply.contains("MARMALADE"), "{reply}");
    let compacted = live.reply("/compact").await;
    assert!(!compacted.contains("rror"), "{compacted}");
    live.claude.end().await;

    let unknown = Project::new();
    let conversation = Conversation::Resume(unknown.id.clone());
    let error = unknown.open(conversation).await.err();
    assert_eq!(error, Some(StartError::NoConversation));
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn what_a_dead_daemon_left_can_be_ended_and_resumed() {
    let project = Project::new();
    let mut live = project.start().await;
    let command = live.run_command("sleep 302").await;
    let saved = serde_json::to_string(live.claude.process()).unwrap();

    let saved: ProcessId = serde_json::from_str(&saved).unwrap();
    let ended = saved.clone();
    let end = move || end_tree(&ended, Duration::from_secs(5));
    tokio::task::spawn_blocking(end).await.unwrap();

    assert!(!saved.is_alive() && !command.is_alive());
    let mut live = project.resume().await;
    assert!(live.reply("Reply PONG.").await.contains("PONG"));
    live.claude.end().await;
}

#[tokio::test]
#[ignore = "needs a signed-in claude"]
async fn the_projects_claude_md_is_loaded() {
    let project = Project::new();
    std::fs::write(project.path("CLAUDE.md"), "The code word is MARMALADE.\n").unwrap();
    let mut live = project.start().await;

    let reply = live
        .reply("What is the code word? Answer from your instructions, without tools.")
        .await;

    assert!(reply.contains("MARMALADE"), "{reply}");
    live.claude.end().await;
}
