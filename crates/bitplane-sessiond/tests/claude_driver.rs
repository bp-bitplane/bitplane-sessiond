//! The Claude driver against a `claude` that plays scripted exchanges.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bitplane_sessiond::adjutant::claude::{
    Answer, AnswerError, Claude, Context, Conversation, Event, Events, Exit, SendError, Settings,
    StartError, State, Status, Stopped, Timing,
};
use bitplane_sessiond::env::EnvMap;
use bitplane_sessiond::module::AgentSetup;
use bitplane_sessiond::process::ProcessId;
use serde_json::{Value, json};

const FAKE: &str = include_str!("fixtures/fake-claude-control.sh");
const TIMING: Timing = Timing {
    start: Duration::from_secs(10),
    interrupt: Duration::from_millis(300),
    grace: Duration::from_millis(500),
};

struct Fake {
    dir: tempfile::TempDir,
}

struct Run {
    claude: Claude,
    events: Events,
}

impl Fake {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = Self { dir };
        std::fs::create_dir(fake.path("plane")).unwrap();
        std::fs::write(fake.path("script"), script).unwrap();
        // Not written and run by this process: a fork in another test could
        // hold it open for writing meanwhile, and running it would fail.
        std::fs::write(fake.path("claude.sh"), FAKE).unwrap();
        let script = format!(
            "printf '#!/bin/sh\\nexec sh {0}.sh \"$@\"\\n' > {0} && chmod +x {0}",
            fake.path("claude").display()
        );
        let written = std::process::Command::new("sh")
            .args(["-c", &script])
            .status();
        assert!(written.unwrap().success());
        fake
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Every message the driver wrote, in order.
    fn received(&self) -> Vec<Value> {
        let lines = self.read("stdin");
        lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The control requests of this kind the driver wrote.
    fn requests(&self, subtype: &str) -> Vec<Value> {
        let requests = self.received().into_iter().map(|m| m["request"].clone());
        requests.filter(|r| r["subtype"] == subtype).collect()
    }

    /// What the driver answered to Claude's request `ask`.
    fn answer_to(&self, ask: &str) -> Value {
        let mut answers = self.received().into_iter().map(|m| m["response"].clone());
        answers.find(|r| r["request_id"] == ask).unwrap()
    }

    async fn try_start(
        &self,
        conversation: Conversation,
        settings: Settings,
    ) -> Result<Run, StartError> {
        self.start_within(conversation, settings, TIMING).await
    }

    async fn start_within(
        &self,
        conversation: Conversation,
        settings: Settings,
        timing: Timing,
    ) -> Result<Run, StartError> {
        let env = EnvMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("FAKE".into(), self.dir.path().display().to_string()),
            ("CLAUDECODE".into(), "1".into()),
        ]);
        let setup = AgentSetup {
            env: Arc::new(env),
            command: Some(Ok(self.path("claude"))),
        };
        let cwd = self.path("plane");
        let (claude, events) = Claude::start(&setup, &cwd, conversation, &settings, timing).await?;
        Ok(Run { claude, events })
    }

    async fn start(&self) -> Run {
        self.try_start(Conversation::New("c1".into()), Settings::default())
            .await
            .unwrap()
    }
}

impl Run {
    async fn next(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(10), self.events.recv())
            .await
            .expect("no event in time")
            .expect("the driver is gone")
    }

    async fn status(&mut self, wanted: impl Fn(&Status) -> bool) -> Status {
        loop {
            match self.next().await {
                Event::Status(status) if wanted(&status) => return status,
                Event::Exited(exit) => panic!("claude exited: {exit:?}"),
                _ => {}
            }
        }
    }

    async fn state(&mut self, state: State) -> Status {
        self.status(|status| status.state == state).await
    }

    async fn exit(&mut self) -> Exit {
        loop {
            if let Event::Exited(exit) = self.next().await {
                return exit;
            }
        }
    }

    /// The messages passed on until one holds `text`, and that one.
    async fn messages_to(&mut self, text: &str) -> Vec<Value> {
        let mut messages = Vec::new();
        loop {
            if let Event::Message(message) = self.next().await {
                let last = message.to_string().contains(text);
                messages.push(message);
                if last {
                    return messages;
                }
            }
        }
    }
}

#[tokio::test]
async fn a_message_runs_a_turn_and_its_end_reports_the_context_use() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
emit '{"type":"brand_new","kept":[1,2]}'
state idle
"#,
    );
    let mut run = fake.start().await;

    run.claude.send("m1", "Say \"hi\"\nto me").unwrap();

    run.state(State::Busy).await;
    let messages = run.messages_to("brand_new").await;
    assert_eq!(
        messages.last().unwrap(),
        &json!({ "type": "brand_new", "kept": [1, 2] })
    );
    run.state(State::Idle).await;
    let status = run.status(|status| status.context.is_some()).await;
    assert_eq!(
        status.context,
        Some(Context {
            used: 1200,
            max: 400_000
        })
    );
    let sent = fake.received();
    let sent = sent.iter().find(|m| m["type"] == "user").unwrap();
    assert_eq!(sent["uuid"], "m1");
    assert_eq!(
        sent["message"],
        json!({ "role": "user", "content": "Say \"hi\"\nto me" })
    );
    run.claude.end().await;
}

#[tokio::test]
async fn claude_starts_in_the_plane_root_with_an_agent_terminals_env() {
    let fake = Fake::new("");
    let run = fake.start().await;

    let argv = fake.read("argv");
    let argv: Vec<_> = argv.lines().collect();
    assert_eq!(
        argv,
        [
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
            "--session-id",
            "c1",
        ]
    );
    let plane = std::fs::canonicalize(fake.path("plane")).unwrap();
    assert_eq!(fake.read("cwd").trim(), plane.to_str().unwrap());
    let env = fake.read("env");
    assert!(env.contains("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS=1\n"));
    assert!(env.contains("CLAUDE_CODE_BG_TASKS_REPORT_RUNNING=0\n"));
    assert!(!env.contains("CLAUDECODE="));
    assert_eq!(run.claude.version(), "2.1.358");
    assert_eq!(
        run.claude.options().commands,
        json!([{ "name": "compact" }])
    );
    run.claude.end().await;
}

#[tokio::test]
async fn a_resumed_conversation_gets_its_settings_again() {
    let fake = Fake::new("");
    let settings = Settings {
        effort: Some("high".into()),
        ..Settings::default()
    };

    let run = fake
        .try_start(Conversation::Resume("c1".into()), settings)
        .await
        .unwrap();

    assert!(fake.read("argv").ends_with("--resume\nc1\n"));
    assert_eq!(
        fake.requests("set_model"),
        [json!({ "subtype": "set_model", "model": null })]
    );
    assert_eq!(
        fake.requests("apply_flag_settings"),
        [json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": "high" } })]
    );
    assert!(fake.requests("set_permission_mode").is_empty());
    run.claude.end().await;
}

#[tokio::test]
async fn a_model_that_is_gone_does_not_keep_a_conversation_closed() {
    let fake = Fake::new("expect '\"subtype\":\"set_model\"'\nrefuse 'no such model'\n");
    let settings = Settings {
        model: Some("old".into()),
        ..Settings::default()
    };

    let mut run = fake
        .try_start(Conversation::Resume("c1".into()), settings)
        .await
        .unwrap();

    while run.next().await != Event::Notice("no such model".into()) {}
    assert_eq!(fake.requests("apply_flag_settings").len(), 1);
    run.claude.end().await;
}

#[tokio::test]
async fn settings_claude_would_not_refuse_itself_are_checked() {
    let fake = Fake::new("");
    let run = fake.start().await;
    let with = |effort: Option<&str>, mode: Option<&str>| Settings {
        model: None,
        effort: effort.map(String::from),
        permission_mode: mode.map(String::from),
    };

    assert!(
        run.claude
            .configure(&with(Some("huge"), None))
            .await
            .is_err()
    );
    let bypass = with(None, Some("bypassPermissions"));
    assert!(run.claude.configure(&bypass).await.is_err());
    assert_eq!(
        run.claude.configure(&with(None, Some("plan"))).await,
        Ok(())
    );

    assert_eq!(
        fake.requests("set_permission_mode"),
        [json!({ "subtype": "set_permission_mode", "mode": "plan" })]
    );
    run.claude.end().await;
}

#[tokio::test]
async fn an_old_claude_is_refused() {
    for version in ["2.1.357", "1.9.999"] {
        let fake = Fake::new("");
        std::fs::write(fake.path("version"), version).unwrap();

        let error = fake
            .try_start(Conversation::New("c1".into()), Settings::default())
            .await
            .err();

        let Some(StartError::TooOld(message)) = error else {
            panic!("{error:?}");
        };
        assert!(message.contains("update Claude Code"), "{message}");
    }
}

#[tokio::test]
async fn a_conversation_claude_no_longer_has_is_told_apart() {
    let fake = Fake::new("echo 'No conversation found with session ID: c1' >&2; exit 1");

    let error = fake
        .try_start(Conversation::Resume("c1".into()), Settings::default())
        .await
        .err();

    assert_eq!(error, Some(StartError::NoConversation));
}

#[tokio::test]
async fn account_data_is_not_passed_on() {
    let fake = Fake::new("expect '\"type\":\"user\"'\ntake_up\nemit '{\"type\":\"last\"}'\n");
    let mut run = fake.start().await;
    run.claude.send("m1", "hi").unwrap();

    let messages = run.messages_to("last").await;

    assert!(!json!(messages).to_string().contains("someone@example.com"));
    assert!(!format!("{:?}", run.claude.options()).contains("someone@example.com"));
    run.claude.end().await;
}

#[tokio::test]
async fn an_approval_is_answered_once_in_claudes_words() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
ask a1 Bash '{"command":"ls"}'
ask a2 ExitPlanMode '{"plan":"p"}'
ask a3 Bash '{"command":"rm x"}'
ask a4 Bash '{"command":"rm y"}'
expect '"request_id":"a4"'
state idle
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    run.messages_to("a4").await;
    let allow = |mode: Option<&str>| Answer::Allow {
        mode: mode.map(String::from),
    };
    let deny = |message: Option<&str>| Answer::Deny {
        message: message.map(String::from),
    };

    let answer = |ask: &str, answer: Answer| run.claude.answer(ask, &answer);
    assert_eq!(answer("a1", allow(None)), Ok(()));
    assert_eq!(answer("a1", deny(None)), Err(AnswerError::Gone));
    assert_eq!(
        answer("a2", allow(Some("bypassPermissions"))),
        Err(AnswerError::Invalid)
    );
    assert_eq!(answer("a2", allow(Some("acceptEdits"))), Ok(()));
    assert_eq!(answer("a3", deny(Some("use git"))), Ok(()));
    assert_eq!(answer("a4", deny(None)), Ok(()));
    run.state(State::Idle).await;

    assert_eq!(
        fake.answer_to("a1")["response"],
        json!({ "behavior": "allow", "updatedInput": { "command": "ls" } })
    );
    assert_eq!(
        fake.answer_to("a2")["response"],
        json!({
            "behavior": "allow",
            "updatedInput": { "plan": "p" },
            "updatedPermissions": [
                { "type": "setMode", "mode": "acceptEdits", "destination": "session" }
            ],
        })
    );
    assert_eq!(
        fake.answer_to("a3")["response"],
        json!({ "behavior": "deny", "message": "The user refused this and said: use git" })
    );
    assert_eq!(
        fake.answer_to("a4")["response"],
        json!({ "behavior": "deny", "message": "The user refused this." })
    );
    run.claude.end().await;
}

#[tokio::test]
async fn a_question_gets_its_answers_by_its_text() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
ask a1 Bash '{"command":"ls"}'
ask q1 AskUserQuestion '{"questions":[{"question":"Which?"},{"question":"Extras?"}]}'
expect '"request_id":"q1"'
emit '{"type":"answered"}'
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    run.messages_to("q1").await;
    let answers: Answer = serde_json::from_value(json!({
        "type": "answers",
        "answers": { "Which?": ["Czech"], "Extras?": ["Titles", "Emoji"] },
    }))
    .unwrap();

    assert_eq!(run.claude.answer("a1", &answers), Err(AnswerError::Invalid));
    assert_eq!(run.claude.answer("q1", &answers), Ok(()));
    run.messages_to("answered").await;

    let input = &fake.answer_to("q1")["response"]["updatedInput"];
    assert_eq!(input["questions"][0]["question"], "Which?");
    assert_eq!(
        input["answers"],
        json!({ "Which?": "Czech", "Extras?": ["Titles", "Emoji"] })
    );
    run.claude.end().await;
}

#[tokio::test]
async fn a_withdrawn_approval_can_no_longer_be_answered() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
ask a1 Bash '{"command":"ls"}'
emit '{"type":"control_cancel_request","request_id":"a1"}'
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();

    run.state(State::Waiting).await;
    run.state(State::Busy).await;

    let allow = Answer::Allow { mode: None };
    assert_eq!(run.claude.answer("a1", &allow), Err(AnswerError::Gone));
    run.claude.end().await;
}

#[tokio::test]
async fn a_request_the_driver_does_not_know_is_refused_instead_of_left_open() {
    let fake = Fake::new(
        r#"
emit '{"type":"control_request","request_id":"e1","request":{"subtype":"elicitation"}}'
expect '"request_id":"e1"'
emit '{"type":"refused"}'
"#,
    );
    let mut run = fake.start().await;

    run.messages_to("refused").await;

    assert_eq!(fake.answer_to("e1")["subtype"], "error");
    run.claude.end().await;
}

#[tokio::test]
async fn an_idle_from_before_a_message_does_not_end_its_turn() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
state running
state idle
emit '{"type":"own_turn_over"}'
expect '"subtype":"set_model"'
respond '{}'
take_up
emit '{"type":"taken_up"}'
state idle
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();

    run.messages_to("own_turn_over").await;
    assert_eq!(run.claude.send("m2", "more"), Err(SendError::Busy));
    run.claude.configure(&Settings::default()).await.unwrap();
    run.messages_to("taken_up").await;
    run.state(State::Idle).await;

    assert_eq!(run.claude.send("m2", "more"), Ok(()));
    run.claude.end().await;
}

#[tokio::test]
async fn background_work_the_mode_and_a_new_session_id_are_followed() {
    let fake = Fake::new(
        r#"
emit '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1"},{"task_id":"b2"}]}'
emit '{"type":"system","subtype":"status","status":null,"permissionMode":"plan"}'
emit '{"type":"system","subtype":"init","session_id":"c2","permissionMode":"plan"}'
"#,
    );
    let mut run = fake.start().await;

    let status = run.status(|status| status.agent_session == "c2").await;

    assert_eq!(status.background, 2);
    assert_eq!(status.permission_mode.as_deref(), Some("plan"));
    assert_eq!(status.state, State::Idle);
    run.claude.end().await;
}

#[tokio::test]
async fn stop_interrupts_the_turn_and_drops_what_is_queued() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
expect '"subtype":"interrupt"'
respond '{"still_queued":[]}'
state idle
expect '"type":"user"'
take_up
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    run.state(State::Busy).await;

    assert_eq!(run.claude.stop().await, Stopped::Interrupted);
    run.state(State::Idle).await;

    assert_eq!(
        fake.requests("interrupt"),
        [json!({ "subtype": "interrupt", "cancel_queued": true })]
    );
    assert_eq!(run.claude.send("m2", "more"), Ok(()));
    run.claude.end().await;
}

#[tokio::test]
async fn a_stop_that_times_out_ends_claude_with_everything_below_it() {
    let fake = Fake::new(
        r#"
trap '' TERM
expect '"type":"user"'
take_up
sleep 60 &
emit "{\"type\":\"child\",\"pid\":$!}"
wait
sleep 61
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    let messages = run.messages_to("child").await;
    let child = messages.last().unwrap()["pid"].as_u64().unwrap() as u32;
    let child = ProcessId::of(child).unwrap();
    let claude = run.claude.process().clone();

    assert_eq!(run.claude.stop().await, Stopped::Ended);

    assert!(!claude.is_alive());
    assert!(!child.is_alive());
    let exit = run.exit().await;
    assert!(exit.cut);
    assert_eq!(
        exit.error.as_deref(),
        Some("Claude did not react to the stop")
    );
}

#[tokio::test]
async fn a_crash_cuts_the_turn_and_says_why() {
    let fake = Fake::new(
        r#"
expect '"type":"user"'
take_up
ask a1 Bash '{"command":"ls"}'
echo "out of luck" >&2
exit 3
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();

    let exit = run.exit().await;

    assert!(exit.cut);
    assert_eq!(exit.error.as_deref(), Some("out of luck"));
    let allow = Answer::Allow { mode: None };
    assert_eq!(run.claude.answer("a1", &allow), Err(AnswerError::Gone));
    assert_eq!(run.claude.send("m2", "more"), Err(SendError::Exited));
    assert_eq!(run.claude.stop().await, Stopped::Ended);
}

#[tokio::test]
async fn what_claude_prints_while_it_ends_is_still_passed_on() {
    let fake = Fake::new(
        r#"
trap 'emit "{\"type\":\"last_words\"}"; exit 143' TERM
expect '"type":"user"'
take_up
emit '{"type":"working"}'
while :; do sleep 0.05; done
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    run.messages_to("working").await;

    run.claude.end().await;

    run.messages_to("last_words").await;
    assert_eq!(
        run.next().await,
        Event::Exited(Exit {
            cut: true,
            error: None
        })
    );
}

#[tokio::test]
async fn an_effort_claude_no_longer_has_does_not_cost_the_model() {
    let fake = Fake::new("");
    let settings = Settings {
        model: Some("haiku".into()),
        effort: Some("gone".into()),
        permission_mode: None,
    };

    let run = fake
        .try_start(Conversation::Resume("c1".into()), settings)
        .await
        .unwrap();

    assert_eq!(
        fake.requests("set_model"),
        [json!({ "subtype": "set_model", "model": "haiku" })]
    );
    run.claude.end().await;
}

#[tokio::test]
async fn a_claude_that_never_takes_its_settings_does_not_start() {
    let fake = Fake::new("expect '\"subtype\":\"set_model\"'\n");
    let timing = Timing {
        start: Duration::from_secs(1),
        ..TIMING
    };

    let started = fake.start_within(Conversation::New("c1".into()), Settings::default(), timing);

    assert!(matches!(started.await.err(), Some(StartError::Failed(_))));
}

#[tokio::test]
async fn an_approval_of_background_work_does_not_block_a_message() {
    let fake = Fake::new("ask a1 Bash '{\"command\":\"ls\"}'\n");
    let mut run = fake.start().await;
    let status = run.state(State::Waiting).await;
    assert!(!status.in_turn);

    assert_eq!(run.claude.send("m1", "go"), Ok(()));
    let status = run.status(|status| status.in_turn).await;
    assert_eq!(status.state, State::Waiting);
    run.claude.end().await;
}

#[tokio::test]
async fn an_idle_that_comes_too_late_for_a_stop_leaves_the_turn_cut() {
    let fake = Fake::new(
        r#"
trap 'state idle; exit 143' TERM
expect '"type":"user"'
take_up
emit '{"type":"working"}'
while :; do sleep 0.05; done
"#,
    );
    let mut run = fake.start().await;
    run.claude.send("m1", "go").unwrap();
    run.messages_to("working").await;

    assert_eq!(run.claude.stop().await, Stopped::Ended);

    assert!(run.exit().await.cut);
}
