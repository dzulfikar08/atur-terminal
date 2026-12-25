//! Threads against a stand-in ACP agent written in `sh`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use atur_agent::AgentSpec;
use muxy_protocol::{
    AgentAccess, AgentDecision, AgentProvider, AgentReply, AgentState, ApprovalResolvedEvent,
    ErrorCode, Message, OperationId, ReplyBody, RequestId, ServerPath, SessionId, SessionInfo,
    SessionStatus, StartThread, ThreadEvent, ThreadLink, ThreadRecord,
};

mod children;
mod pull_requests;
mod scheduled;

use super::discover;
use crate::connection::Outbox;
use crate::{Registry, ServerEvent, ServerSettings};

/// Answers ACP, replying "hi" in two chunks far enough apart to become two
/// records. A prompt containing "shot" (or "other-shot") reads a screenshot
/// first, a PNG of 2×2 (or 3×2). A prompt containing "ask" asks for
/// permission first; with
/// `ONE_TURN` set the agent exits after its first turn.
const AGENT: &str = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) reply "$id" '{"protocolVersion":1}' ;;
    *'"session/new"'*) reply "$id" '{"sessionId":"s1"}' ;;
    *'"session/load"'*) reply "$id" '{}' ;;
    *'"session/prompt"'*)
      case "$line" in *ask*)
        echo '{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"t1","kind":"execute","title":"make"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}'
        read -r answer ;;
      esac
      case "$line" in
        *other-shot*) png=iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAD0lEQVR4nGNgYPgPQzAWADXeBfvilmCeAAAAAElFTkSuQmCC ;;
        *shot*) png=iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg== ;;
        *) png= ;;
      esac
      if [ -n "$png" ]; then
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"shot-%s","kind":"read","title":"shot.png"}}}\n' "$id"
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call_update","toolCallId":"shot-%s","status":"completed","content":[{"type":"content","content":{"type":"image","mimeType":"image/png","data":"%s"}}]}}}\n' "$id" "$png"
      fi
      chunk() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1"; }
      case "$line" in *retitle*) printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"session_info_update","title":"Agent title"}}}\n' ;; esac
      chunk h; sleep 0.5; chunk i
      case "$line" in *'"mimeType":"image/png"'*) chunk image ;; esac
      reply "$id" '{"stopReason":"end_turn"}'
      [ -n "$ONE_TURN" ] && exit 0 ;;
  esac
done
"#;

/// Answers Claude Code's stream-json protocol: a prompt containing "ask"
/// asks `AskUserQuestion` and writes the reply it gets to `$REPLY_FILE`; one
/// containing "abandon" asks and ends the turn without waiting.
const CLAUDE_ASKS: &str = r#"
while read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
      case "$line" in *plan*)
        printf '%s\n' '{"type":"control_request","request_id":"x1","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"t2","input":{"plan":"Plan\n1. Do it"}}}'
        read -r reply; printf '%s\n' "$reply" > "$REPLY_FILE" ;;
      esac
      case "$line" in *ask*|*abandon*)
        echo '{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"t1","input":{"questions":[{"question":"Which database?","header":"Database","multiSelect":false,"options":[{"label":"SQLite","description":"One file"},{"label":"Postgres","description":"A server"}]}]}}}'
        case "$line" in *ask*) read -r reply; printf '%s\n' "$reply" > "$REPLY_FILE" ;; esac ;;
      esac
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
"#;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A 2×2 PNG.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0,
    0, 0, 253, 212, 154, 115, 0, 0, 0, 16, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 68, 12,
    16, 10, 0, 31, 238, 3, 253, 139, 95, 20, 212, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

struct Fixture {
    root: PathBuf,
    registry: Arc<Registry>,
    events: Receiver<ServerEvent>,
    /// Leaves the folder for the next server.
    keep: bool,
}

impl Fixture {
    fn memory() -> Self {
        let root = temp_root();
        let (send, events) = mpsc::channel();
        let registry = Arc::new(Registry::new(ServerSettings::default(), send));
        let fixture = Self {
            root,
            registry,
            events,
            keep: false,
        };
        fixture.fake(false);
        fixture
    }

    fn persistent(root: PathBuf) -> Self {
        let (send, events) = mpsc::channel();
        let registry = Arc::new(
            Registry::persistent(ServerSettings::default(), send, &root.join("sessions")).unwrap(),
        );
        let fixture = Self {
            root,
            registry,
            events,
            keep: false,
        };
        fixture.fake(false);
        fixture
    }

    fn fake(&self, one_turn: bool) {
        let mut spec = AgentSpec::antigravity(std::env::temp_dir());
        "sh".clone_into(&mut spec.program);
        spec.args = vec!["-c".to_owned(), AGENT.to_owned()];
        if one_turn {
            spec.env = vec![("ONE_TURN".to_owned(), "1".to_owned())];
        }
        *self
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec);
    }

    fn start(&self, prompt: Option<&str>) -> SessionInfo {
        self.start_with(AgentProvider::Antigravity, prompt)
    }

    fn start_with(&self, agent: AgentProvider, prompt: Option<&str>) -> SessionInfo {
        self.start_request(agent, prompt, None)
    }

    fn start_request(
        &self,
        agent: AgentProvider,
        prompt: Option<&str>,
        link: Option<ThreadLink>,
    ) -> SessionInfo {
        self.start_marked(agent, prompt, link, None)
    }

    fn start_marked(
        &self,
        agent: AgentProvider,
        prompt: Option<&str>,
        link: Option<ThreadLink>,
        origin: Option<muxy_protocol::ThreadOrigin>,
    ) -> SessionInfo {
        self.registry
            .start_thread(
                &StartThread {
                    plan: false,
                    project: self.registry.home_project(),
                    operation: OperationId::new(),
                    directory: ServerPath(self.root.as_os_str().as_encoded_bytes().to_vec()),
                    agent,
                    model: None,
                    access: AgentAccess::Ask,
                    resume: None,
                    prompt: prompt.map(str::to_owned),
                    link,
                    effort: None,
                    fast: false,
                    images: Vec::new(),
                    origin: origin.map(Box::new),
                },
                None,
            )
            .unwrap()
    }

    /// The thread's records once `done` holds for them, read again after
    /// the seals queued by then finished.
    fn wait(&self, id: SessionId, done: impl Fn(&[ThreadRecord]) -> bool) -> Vec<ThreadRecord> {
        let read = || {
            self.registry
                .thread(id)
                .unwrap()
                .history(u64::MAX, 512)
                .unwrap()
                .records
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let records = read();
            if done(&records) {
                // Seals compress in the background; read what they merged.
                self.registry.threads.settle();
                return read();
            }
            assert!(Instant::now() < deadline, "timed out: {records:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.registry.shutdown();
        if !self.keep {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "atur-thread-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    // Resolved, as a shell reports its folder: on macOS the temp folder
    // `/var/…` is `/private/var/…`.
    fs::canonicalize(root).unwrap()
}

fn finished(records: &[ThreadRecord]) -> usize {
    records
        .iter()
        .filter(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
        .count()
}

fn kinds(records: &[ThreadRecord]) -> Vec<&'static str> {
    records
        .iter()
        .map(|record| match &record.event {
            ThreadEvent::Prompt(_) => "prompt",
            ThreadEvent::Ready(_) => "ready",
            ThreadEvent::TurnStarted(_) => "started",
            ThreadEvent::TextDelta(_) => "text",
            ThreadEvent::ApprovalRequested(_) => "asked",
            ThreadEvent::ApprovalResolved(_) => "answered",
            ThreadEvent::QuestionRequested(_) => "question",
            ThreadEvent::QuestionResolved(_) => "question resolved",
            ThreadEvent::TurnFinished(_) => "finished",
            ThreadEvent::Exited(_) => "exited",
            ThreadEvent::HandedOff(handed) if handed.terminal.is_some() => "to terminal",
            ThreadEvent::HandedOff(_) => "back",
            ThreadEvent::Linked(linked) if linked.link.is_some() => "linked",
            ThreadEvent::Linked(_) => "unlinked",
            ThreadEvent::Configured(_) => "configured",
            ThreadEvent::Checkpoint(_) => "checkpoint",
            ThreadEvent::Rewound(_) => "rewound",
            _ => "other",
        })
        .collect()
}

/// [`kinds`] with a first prompt before `ready`: the agent starts before the
/// prompt is saved, so either may come first.
fn kinds_in_order(records: &[ThreadRecord]) -> Vec<&'static str> {
    let mut kinds = kinds(records);
    if kinds.starts_with(&["ready", "prompt"]) {
        kinds.swap(0, 1);
    }
    kinds
}

#[test]
fn a_thread_runs_a_turn_and_is_listed_as_a_thread() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("Say hello\nplease"));
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert_eq!(
        kinds_in_order(&records),
        ["prompt", "ready", "started", "text", "finished"]
    );

    let sessions = fixture
        .registry
        .list_project_sessions(info.project, None, None)
        .unwrap()
        .sessions;
    let listed = sessions.iter().find(|s| s.info.id == info.id).unwrap();
    assert_eq!(listed.status, SessionStatus::Live);
    let thread = listed.thread.as_ref().unwrap();
    assert_eq!(thread.provider, AgentProvider::Antigravity);
    assert_eq!(thread.title, "Say hello");

    let activity = fixture.registry.activity.snapshot();
    let agent = activity
        .agents
        .iter()
        .find(|agent| agent.session == info.id)
        .unwrap();
    assert_eq!(agent.state, AgentState::Done);
    let listed = fixture.registry.list_threads();
    let entry = listed
        .iter()
        .find(|entry| entry.session == info.id)
        .unwrap();
    assert_eq!(
        (entry.provider, entry.title.as_str(), entry.state),
        (AgentProvider::Antigravity, "Say hello", AgentState::Done)
    );
    assert!(entry.updated > now_ms() - 3_600_000);
    // Saved with the finished turn, for after a restart.
    let saved: super::Meta = serde_json::from_slice(
        &fs::read(fixture.registry.threads.folder(info.id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert!(saved.updated > 0 && saved.updated <= entry.updated);

    // Apps that list it as a terminal can't attach to it.
    let error = fixture.registry.ensure_terminal(info.id).unwrap_err();
    assert_eq!(error.code(), ErrorCode::BadRequest);
}

#[test]
fn an_approval_is_answered_once_and_resolved_for_everyone() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| {
        records
            .iter()
            .any(|r| matches!(r.event, ThreadEvent::ApprovalRequested(_)))
    });
    let thread = fixture.registry.thread(info.id).unwrap();
    assert_eq!(
        fixture
            .registry
            .activity
            .snapshot()
            .agents
            .iter()
            .find(|agent| agent.session == info.id)
            .map(|agent| agent.state),
        Some(AgentState::Blocked)
    );
    thread.answer("p1", AgentDecision::Allow).unwrap();
    let again = thread.answer("p1", AgentDecision::Allow).unwrap_err();
    assert_eq!(again.message(), "approval no longer waiting");

    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert_eq!(
        kinds_in_order(&records),
        [
            "prompt", "ready", "started", "asked", "answered", "text", "finished"
        ]
    );
    assert!(records.iter().any(|record| record.event
        == ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
            id: "p1".to_owned(),
            decision: Some(AgentDecision::Allow),
        })));
}

impl Fixture {
    /// Claude Code asking questions ([`CLAUDE_ASKS`]); returns the file its
    /// reply is written to.
    fn fake_claude(&self) -> PathBuf {
        let reply = self.root.join("claude-reply.json");
        let mut spec = AgentSpec::claude(std::env::temp_dir());
        "sh".clone_into(&mut spec.program);
        spec.args = vec!["-c".to_owned(), CLAUDE_ASKS.to_owned()];
        spec.env = vec![("REPLY_FILE".to_owned(), reply.display().to_string())];
        *self
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec);
        reply
    }
}

fn question_asked(records: &[ThreadRecord]) -> bool {
    records
        .iter()
        .any(|r| matches!(r.event, ThreadEvent::QuestionRequested(_)))
}

fn choose(label: &str) -> muxy_protocol::QuestionAnswer {
    muxy_protocol::QuestionAnswer {
        selected: vec![label.to_owned()],
        text: None,
    }
}

#[test]
fn a_question_blocks_the_thread_until_an_answer_reaches_the_agent() {
    let fixture = Fixture::memory();
    let reply_file = fixture.fake_claude();
    let info = fixture.start_with(AgentProvider::Claude, Some("please ask"));
    let records = fixture.wait(info.id, question_asked);
    let thread = fixture.registry.thread(info.id).unwrap();

    let request = records
        .iter()
        .find_map(|r| match &r.event {
            ThreadEvent::QuestionRequested(request) => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(request.id, "q1");
    assert_eq!(request.item.as_deref(), Some("t1"));
    assert_eq!(request.questions[0].options[1].label, "Postgres");
    // Pending: a client that connects now sees it, and the thread needs the user.
    assert_eq!(thread.info().pending_questions, [request]);
    assert_eq!(thread.info().state, AgentState::Blocked);
    assert_eq!(
        fixture
            .registry
            .activity
            .snapshot()
            .agents
            .iter()
            .find(|agent| agent.session == info.id)
            .map(|agent| agent.state),
        Some(AgentState::Blocked)
    );

    // Wrong number of answers, and unknown questions, change nothing.
    let wrong = thread
        .answer_question("q1", Some(vec![choose("a"), choose("b")]))
        .unwrap_err();
    assert_eq!(wrong.code(), ErrorCode::BadRequest);
    let unknown = thread.answer_question("nope", None).unwrap_err();
    assert_eq!(unknown.message(), "question no longer waiting");
    assert_eq!(thread.info().pending_questions.len(), 1);

    thread
        .answer_question("q1", Some(vec![choose("Postgres")]))
        .unwrap();
    let again = thread.answer_question("q1", None).unwrap_err();
    assert_eq!(again.message(), "question no longer waiting");
    assert!(thread.info().pending_questions.is_empty());

    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert_eq!(
        kinds(&records),
        [
            "prompt",
            "checkpoint",
            "started",
            "ready",
            "question",
            "question resolved",
            "other", // usage
            "finished"
        ]
    );
    assert!(records.iter().any(|record| record.event
        == ThreadEvent::QuestionResolved(muxy_protocol::QuestionResolvedEvent {
            id: "q1".to_owned(),
            answered: true,
        })));

    // The agent got what the user chose, with the tool's own input.
    let sent: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(reply_file).unwrap()).unwrap();
    assert_eq!(sent["response"]["request_id"], "q1");
    assert_eq!(sent["response"]["response"]["behavior"], "allow");
    assert_eq!(
        sent["response"]["response"]["updatedInput"]["answers"]["Which database?"],
        "Postgres"
    );
}

/// Claude Code's `ExitPlanMode` becomes a proposed plan in the transcript,
/// which a client that connects later reads too; the tool is denied so the
/// turn ends without leaving plan mode.
#[test]
fn a_proposed_plan_is_recorded_and_the_tool_denied() {
    let fixture = Fixture::memory();
    let reply_file = fixture.fake_claude();
    let info = fixture.start_with(AgentProvider::Claude, Some("make a plan"));
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let plan = records
        .iter()
        .find_map(|record| match &record.event {
            ThreadEvent::PlanProposed(text) => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(plan.item, "t2");
    assert_eq!(plan.text, "Plan\n1. Do it");
    // Not an approval waiting for the user.
    assert!(
        !records
            .iter()
            .any(|r| matches!(r.event, ThreadEvent::ApprovalRequested(_)))
    );
    let sent: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(reply_file).unwrap()).unwrap();
    assert_eq!(sent["response"]["request_id"], "x1");
    assert_eq!(sent["response"]["response"]["behavior"], "deny");
}

#[test]
fn a_declined_question_denies_the_tool_and_clears() {
    let fixture = Fixture::memory();
    let reply_file = fixture.fake_claude();
    let info = fixture.start_with(AgentProvider::Claude, Some("please ask"));
    fixture.wait(info.id, question_asked);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.answer_question("q1", None).unwrap();

    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(records.iter().any(|record| record.event
        == ThreadEvent::QuestionResolved(muxy_protocol::QuestionResolvedEvent {
            id: "q1".to_owned(),
            answered: false,
        })));
    assert!(thread.info().pending_questions.is_empty());
    let sent: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(reply_file).unwrap()).unwrap();
    assert_eq!(sent["response"]["response"]["behavior"], "deny");
}

#[test]
fn a_question_the_turn_ends_without_is_withdrawn() {
    let fixture = Fixture::memory();
    fixture.fake_claude();
    let info = fixture.start_with(AgentProvider::Claude, Some("abandon it"));
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let thread = fixture.registry.thread(info.id).unwrap();
    let kinds = kinds(&records);
    let position = |kind| kinds.iter().position(|k| *k == kind).unwrap();
    assert!(position("question") < position("question resolved"));
    assert!(position("question resolved") < position("finished"));
    assert!(thread.info().pending_questions.is_empty());
    assert_ne!(thread.info().state, AgentState::Blocked);
    assert!(thread.answer_question("q1", None).is_err());
}

/// Takes the outbox's next message within a few seconds.
fn next(outbox: &Arc<Outbox>) -> (muxy_protocol::ChannelId, Message) {
    let (send, receive) = mpsc::channel();
    let source = Arc::clone(outbox);
    std::thread::spawn(move || {
        let _ = send.send(source.next());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("no message")
        .expect("outbox closed")
}

#[test]
fn a_client_gets_the_reply_first_then_new_records_on_its_channel() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);

    let outbox = Arc::new(Outbox::new(Arc::default()));
    let channel = muxy_protocol::ChannelId(7);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread
        .open(&outbox, channel, RequestId(3), 2, None)
        .unwrap();
    let (on, message) = next(&outbox);
    assert_eq!(on, muxy_protocol::CONTROL);
    let Message::Reply {
        id: RequestId(3),
        body: ReplyBody::Agent(AgentReply::Opened(opened)),
    } = message
    else {
        panic!("expected the Opened reply, got {message:?}");
    };
    assert_eq!(opened.channel, channel);
    assert_eq!(opened.records.len(), 2);
    assert!(opened.more_before);
    assert_eq!(opened.info.provider, AgentProvider::Antigravity);
    let last = opened.records.last().unwrap().seq;

    thread.prompt("second").unwrap();
    let mut seen = Vec::new();
    while finished(&seen) == 0 {
        let (on, message) = next(&outbox);
        assert_eq!(on, channel);
        let Message::ThreadRecords(records) = message else {
            panic!("expected records, got {message:?}");
        };
        seen.extend(records);
        outbox.ack(channel, seen.last().unwrap().seq);
    }
    assert_eq!(seen.first().unwrap().seq, last + 1);
    // Live, the two chunks are two records; sealing the turn merged them.
    assert_eq!(
        kinds(&seen),
        ["prompt", "started", "text", "text", "finished"]
    );

    // Reconnecting after the first record of that turn: the turn was sealed
    // and merged since, so the client restarts from its first record.
    fixture.registry.threads.settle();
    let channel = muxy_protocol::ChannelId(8);
    thread
        .open(&outbox, channel, RequestId(4), 50, Some(last + 1))
        .unwrap();
    let (_, message) = next(&outbox);
    let Message::Reply {
        body: ReplyBody::Agent(AgentReply::Opened(opened)),
        ..
    } = message
    else {
        panic!("expected the Opened reply, got {message:?}");
    };
    assert_eq!(opened.restart, Some(last + 1));
    assert_eq!(opened.records.first().map(|r| r.seq), Some(last + 1));
}

#[test]
fn an_agent_that_exited_starts_again_on_the_next_prompt() {
    let fixture = Fixture::memory();
    fixture.fake(true);
    let info = fixture.start(Some("one"));
    fixture.wait(info.id, |records| {
        records
            .iter()
            .any(|r| matches!(r.event, ThreadEvent::Exited(_)))
    });
    // The pump notices the exit just after recording it.
    std::thread::sleep(Duration::from_millis(100));
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt("two").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let readies = records
        .iter()
        .filter(|r| matches!(r.event, ThreadEvent::Ready(_)))
        .count();
    assert_eq!(readies, 2);
}

/// Unloads idle threads until `id` is gone, allowing a moment for the
/// agent's event thread to let go of it.
fn unloads(fixture: &Fixture, id: SessionId) -> bool {
    for _ in 0..100 {
        fixture.registry.threads.unload_idle();
        if !fixture.registry.threads.is_loaded(id) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn an_idle_thread_is_unloaded_and_loads_again() {
    let fixture = Fixture::memory();
    fixture.fake(true);
    let info = fixture.start(Some("first"));
    let exited = |records: &[ThreadRecord]| {
        records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::Exited(_)))
    };
    let records = fixture.wait(info.id, exited);
    fixture.registry.threads.settle();

    let thread = fixture.registry.thread(info.id).unwrap();
    let outbox = Arc::new(Outbox::new(Arc::default()));
    let channel = muxy_protocol::ChannelId(3);
    thread
        .open(&outbox, channel, RequestId(1), 50, None)
        .unwrap();
    thread.age(Duration::from_secs(3600));
    drop(thread);
    // A client watching keeps it, however long nothing else happens.
    fixture.registry.threads.unload_idle();
    assert!(fixture.registry.threads.is_loaded(info.id));

    outbox.close_thread(channel, String::new());
    assert!(unloads(&fixture, info.id));
    // Loaded again from its folder, the same records.
    let again = fixture.wait(info.id, |again| again.len() == records.len());
    assert_eq!(again, records);

    // Just used: it stays.
    fixture.registry.threads.unload_idle();
    assert!(fixture.registry.threads.is_loaded(info.id));
}

#[test]
fn closing_a_thread_deletes_it() {
    let fixture = Fixture::memory();
    let info = fixture.start(None);
    let folder = fixture.registry.threads.folder(info.id);
    assert!(folder.join("meta.json").is_file());
    fixture.registry.discard(info.id).unwrap();
    assert!(!folder.exists());
    assert!(fixture.registry.thread(info.id).is_err());
    let ended = fixture.events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(ended, ServerEvent::SessionEnded { id, .. } if id == info.id));
}

#[test]
fn a_thread_outlives_the_server_and_continues() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start(Some("before"));
        fixture.wait(info.id, |records| finished(records) == 1);
        fixture.keep = true;
        info
    };

    let fixture = Fixture::persistent(root);
    let sessions = fixture
        .registry
        .list_project_sessions(info.project, None, None)
        .unwrap()
        .sessions;
    let listed = sessions.iter().find(|s| s.info.id == info.id).unwrap();
    assert_eq!(listed.status, SessionStatus::Ended);
    assert_eq!(listed.thread.as_ref().unwrap().title, "before");

    // The agent starts before the prompt is saved, so either comes first.
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let place = |kind| kinds(&records).iter().position(|k| *k == kind).unwrap();
    assert!(place("prompt") < place("started"));

    fixture
        .registry
        .thread(info.id)
        .unwrap()
        .prompt("after")
        .unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
    let status = fixture
        .registry
        .list_project_sessions(info.project, None, None)
        .unwrap()
        .sessions
        .into_iter()
        .find(|s| s.info.id == info.id)
        .unwrap()
        .status;
    assert_eq!(status, SessionStatus::Live);
}

#[test]
fn a_prompt_over_the_event_limit_is_kept_cut() {
    let fixture = Fixture::memory();
    let info = fixture.start(None);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread
        .prompt(&"x".repeat(muxy_protocol::MAX_EVENT_TEXT + 10))
        .unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    // Every page must pass the checks clients run.
    assert_eq!(muxy_protocol::validate_records(&records), Ok(()));
}

#[test]
fn a_client_that_stops_reading_is_closed_not_buffered_forever() {
    let fixture = Fixture::memory();
    let info = fixture.start(None);
    let outbox = Arc::new(Outbox::new(Arc::default()));
    let channel = muxy_protocol::ChannelId(5);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread
        .open(&outbox, channel, RequestId(1), 1, None)
        .unwrap();
    let big = ThreadRecord {
        seq: 1,
        time: 0,
        event: ThreadEvent::Warning(muxy_protocol::TextEvent {
            text: "x".repeat(200_000),
        }),
    };
    // Nothing reads the outbox, so the queue only grows.
    let mut accepted = 0;
    while outbox.push_thread(channel, vec![big.clone()]) {
        accepted += 1;
        assert!(accepted < 1000, "the queue never filled");
    }
    let mut closed = None;
    while closed.is_none() {
        let (on, message) = next(&outbox);
        if let Message::ThreadClosed(reason) = message {
            assert_eq!(on, channel);
            closed = Some(reason);
        }
    }
    assert!(!closed.unwrap().is_empty());
}

#[test]
fn a_turn_left_open_by_a_stopped_server_is_ended() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start(Some("please ask first"));
        fixture.wait(info.id, |records| {
            records
                .iter()
                .any(|r| matches!(r.event, ThreadEvent::ApprovalRequested(_)))
        });
        fixture.keep = true;
        info
    };
    let fixture = Fixture::persistent(root);
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let n = records.len();
    assert_eq!(kinds(&records)[n - 2..], ["answered", "finished"]);
    assert_eq!(
        records[n - 1].event,
        ThreadEvent::TurnFinished(muxy_protocol::TurnFinishedEvent {
            outcome: muxy_protocol::TurnOutcome::Interrupted
        })
    );
}

fn copy_folder(from: &std::path::Path, to: &std::path::Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_turn_a_dead_server_left_open_ends_when_its_log_did() {
    let root = temp_root();
    let crashed = temp_root();
    let info = {
        let fixture = Fixture::persistent(root);
        let info = fixture.start(Some("please ask first"));
        fixture.wait(info.id, |records| {
            records
                .iter()
                .any(|r| matches!(r.event, ThreadEvent::ApprovalRequested(_)))
        });
        // What a crash leaves: the folder as it is, the turn still open.
        copy_folder(&fixture.root, &crashed);
        info
    };
    // The downtime must not count as the turn's duration.
    std::thread::sleep(Duration::from_millis(60));
    let mut fixture = Fixture::persistent(crashed);
    fixture.keep = false;
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let n = records.len();
    assert_eq!(kinds(&records)[n - 2..], ["answered", "finished"]);
    let last = &records[n - 3];
    assert_eq!(records[n - 1].time, last.time, "stamped when the log ended");
    assert!(records[n - 1].seq > last.seq);
}

#[test]
fn a_thread_handed_to_a_terminal_takes_no_prompts_until_taken_back() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Claude, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);

    let terminal = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap();
    assert_ne!(terminal.id, info.id);
    assert_eq!(terminal.project, info.project);
    assert_eq!(terminal.directory, info.directory);
    assert!(fixture.registry.handle(terminal.id).is_some());
    assert!(!fixture.registry.catalog.is_thread(terminal.id));
    let thread = fixture.registry.thread(info.id).unwrap();
    assert_eq!(thread.handed_to(), Some(terminal.id));
    let records = fixture.wait(info.id, |records| {
        kinds(records).last() == Some(&"to terminal")
    });
    assert_eq!(
        kinds(&records)
            .iter()
            .filter(|kind| **kind == "to terminal")
            .count(),
        1
    );

    // One side drives the session at a time.
    let refused = thread.prompt("second").unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    assert!(
        refused.message().contains("open in a terminal"),
        "{refused:?}"
    );
    assert!(
        fixture
            .registry
            .open_thread_in_terminal(info.id, None)
            .is_err()
    );
    // A thread can't take a thread's place.
    assert!(
        fixture
            .registry
            .thread_from_terminal(info.id, None)
            .is_err()
    );

    let back = fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap();
    assert_eq!(back.id, info.id);
    // No agent ran there (the stand-in typed `true`): the terminal stays.
    assert!(fixture.registry.handle(terminal.id).is_some());
    assert_eq!(thread.handed_to(), None);
    // The next prompt resumes the agent's session.
    thread.prompt("second").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let kinds = kinds(&records);
    let back_at = kinds.iter().position(|kind| *kind == "back").unwrap();
    assert_eq!(kinds[back_at + 1], "prompt");
}

/// Runs a stand-in named `claude` in a terminal, which the server detects as
/// Claude Code, and waits until it does.
fn detected(fixture: &Fixture, session: &SessionInfo) {
    let bin = fixture.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    if !claude.exists() {
        fs::write(&claude, "#!/bin/sh\nsleep 60\n").unwrap();
        let mut permissions = fs::metadata(&claude).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&claude, permissions).unwrap();
    }
    fixture
        .registry
        .handle(session.id)
        .unwrap()
        .send(crate::session::SessionCommand::Input(
            format!("'{}'\r", claude.display()).into_bytes(),
        ))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while fixture.registry.activity.provider(session.id) != Some(AgentProvider::Claude) {
        assert!(Instant::now() < deadline, "the stand-in was not detected");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn taking_back_ends_the_terminal_only_while_its_agent_runs_and_keeps_its_screen() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Claude, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let terminal = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap();
    detected(&fixture, &terminal);
    fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap();
    assert!(fixture.registry.handle(terminal.id).is_none());
    assert_eq!(fixture.registry.thread(info.id).unwrap().handed_to(), None);
    // Ended, not discarded: it stays listed with its screen.
    assert!(
        fixture
            .registry
            .catalog
            .session_status(terminal.id)
            .is_some()
    );
}

#[test]
fn a_thread_takes_its_conversation_back_when_its_terminal_ends() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Codex, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let terminal = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap();
    fixture.registry.end(terminal.id).unwrap();
    // Open views hear of it at once.
    let records = fixture.wait(info.id, |records| kinds(records).last() == Some(&"back"));
    assert_eq!(kinds(&records).last(), Some(&"back"));
    assert_eq!(fixture.registry.thread(info.id).unwrap().handed_to(), None);
}

fn plan_on() -> muxy_protocol::ThreadSettings {
    muxy_protocol::ThreadSettings {
        plan: true,
        ..muxy_protocol::ThreadSettings::default()
    }
}

/// Codex can't resume into plan mode, so its plan-mode thread stays a thread
/// instead of continuing in a terminal without the mode.
#[test]
fn a_codex_thread_in_plan_mode_is_not_handed_to_a_terminal() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Codex, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.configure(plan_on()).unwrap();
    let error = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BadRequest);
    assert_eq!(thread.handed_to(), None);
    assert!(thread.handing().is_err());
    // Out of plan mode it hands off.
    thread
        .configure(muxy_protocol::ThreadSettings::default())
        .unwrap();
    assert!(thread.handing().is_ok_and(|handing| !handing.plan));
}

/// Claude resumes in plan mode, so the handoff carries it.
#[test]
fn a_claude_thread_in_plan_mode_hands_off_with_plan_mode() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Claude, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.configure(plan_on()).unwrap();
    assert!(thread.handing().unwrap().plan);
}

/// Antigravity has no plan mode, so a thread can't be put in it.
#[test]
fn plan_mode_is_refused_for_an_agent_without_it() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let thread = fixture.registry.thread(info.id).unwrap();
    let error = thread.configure(plan_on()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unsupported);
}

#[test]
fn only_one_of_two_hand_offs_at_once_gets_a_terminal() {
    let fixture = Fixture::memory();
    let info = fixture.start_with(AgentProvider::Claude, Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let results: Vec<_> = std::thread::scope(|scope| {
        let tries: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| fixture.registry.open_thread_in_terminal(info.id, None)))
            .collect();
        tries.into_iter().map(|try_| try_.join().unwrap()).collect()
    });
    let opened: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().ok())
        .collect();
    assert_eq!(opened.len(), 1, "{results:?}");
    let thread = fixture.registry.thread(info.id).unwrap();
    assert_eq!(thread.handed_to(), Some(opened[0].id));
    // The loser's terminal is gone.
    assert_eq!(fixture.registry.list().len(), 1);
}

#[test]
fn a_terminals_agent_becomes_a_thread_on_a_session_no_thread_owns() {
    let fixture = Fixture::memory();
    // A thread whose agent session ("s1") sits in the same folder.
    let owner = fixture.start_with(AgentProvider::Claude, Some("first"));
    fixture.wait(owner.id, |records| finished(records) == 1);

    let terminal = fixture
        .registry
        .create(&fixture.root, muxy_protocol::Size { cols: 80, rows: 24 })
        .unwrap();
    detected(&fixture, &terminal);

    // Written after the terminal's agent started; the newest is the
    // thread's.
    let config = fixture.root.join("claude-config");
    let project = config
        .join("projects")
        .join(discover::claude_project(&fixture.root));
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("0199-term.jsonl"), "{}").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(project.join("s1.jsonl"), "{}").unwrap();
    *fixture
        .registry
        .threads
        .agents
        .places
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(discover::Places {
        claude: vec![discover::ClaudePlace {
            provider: AgentProvider::Claude,
            home: discover::AgentHome::Folder(config.clone()),
            folder: config.clone(),
        }],
        codex: None,
    });
    let info = fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap();
    assert_ne!(info.id, owner.id);
    assert_eq!(info.directory, terminal.directory);
    assert!(fixture.registry.handle(terminal.id).is_none());
    // The newest file is the other thread's, so the terminal's is resumed.
    let records = fixture.wait(info.id, |records| kinds(records).contains(&"ready"));
    assert!(records.iter().any(|record| matches!(
        &record.event,
        ThreadEvent::Ready(ready) if ready.agent_session == "0199-term"
    )));
    assert_eq!(
        fixture.registry.threads.index.owner_of("0199-term"),
        Some(info.id)
    );
}

/// A server restarted with another `CLAUDE_CONFIG_DIR` must still find a
/// thread's session: the folder is saved as it was when the thread started.
#[test]
fn a_thread_keeps_the_config_folder_it_started_with() {
    let fixture = Fixture::memory();
    let meta = |id: SessionId| -> super::Meta {
        serde_json::from_slice(
            &fs::read(fixture.registry.threads.folder(id).join("meta.json")).unwrap(),
        )
        .unwrap()
    };
    let claude = fixture.start_with(AgentProvider::Claude, None);
    assert_eq!(
        meta(claude.id).home,
        Some(discover::AgentHome::of_server("CLAUDE_CONFIG_DIR"))
    );
    let codex = fixture.start_with(AgentProvider::Codex, None);
    assert_eq!(
        meta(codex.id).home,
        Some(discover::AgentHome::of_server("CODEX_HOME"))
    );
    // Antigravity has no such folder.
    assert_eq!(meta(fixture.start(None).id).home, None);

    // Saved before the field: it follows the server's environment as before.
    let mut saved = serde_json::to_value(meta(claude.id)).unwrap();
    saved.as_object_mut().unwrap().remove("home");
    let old: super::Meta = serde_json::from_value(saved).unwrap();
    assert_eq!(old.home, None);
}

#[test]
fn only_resumable_agents_and_agent_terminals_switch() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("first"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let refused = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::Unsupported);
    assert_eq!(fixture.registry.thread(info.id).unwrap().handed_to(), None);

    // A terminal without Claude Code or Codex in it stays a terminal.
    let terminal = fixture
        .registry
        .create(&fixture.root, muxy_protocol::Size { cols: 80, rows: 24 })
        .unwrap();
    let refused = fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap_err();
    assert!(refused.message().contains("Claude Code"), "{refused:?}");
    assert!(fixture.registry.handle(terminal.id).is_some());
}

#[test]
fn a_thread_gets_its_conversation_back_when_its_terminal_is_gone() {
    let root = temp_root();
    let (info, terminal) = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start_with(AgentProvider::Codex, Some("first"));
        fixture.wait(info.id, |records| finished(records) == 1);
        let terminal = fixture
            .registry
            .open_thread_in_terminal(info.id, None)
            .unwrap();
        fixture.keep = true;
        (info, terminal)
    };

    // Saved with the thread, and given back once the terminal is gone.
    let fixture = Fixture::persistent(root);
    assert_eq!(
        fixture.registry.threads.index.terminal_of(info.id),
        Some(terminal.id)
    );
    let thread = fixture.registry.thread(info.id).unwrap();
    assert_eq!(thread.handed_to(), Some(terminal.id));
    fixture.registry.release_lost_terminal(info.id, &thread);
    assert_eq!(thread.handed_to(), None);
    thread.prompt("second").unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
}

/// Drives a real agent through the server, for checking an agent update by
/// hand: `ATUR_REAL_AGENT=codex cargo test -p muxy-server real_agent -- --ignored`
/// (also `claude` or `agy`).
#[test]
#[ignore = "starts a real agent"]
fn real_agent() {
    let agent = match std::env::var("ATUR_REAL_AGENT").as_deref() {
        Ok("claude") => AgentProvider::Claude,
        Ok("agy") => AgentProvider::Antigravity,
        _ => AgentProvider::Codex,
    };
    let fixture = Fixture::memory();
    *fixture
        .registry
        .threads
        .agents
        .fake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    let info = fixture
        .registry
        .start_thread(
            &StartThread {
                plan: false,
                project: fixture.registry.home_project(),
                operation: OperationId::new(),
                directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
                agent,
                model: None,
                access: AgentAccess::Ask,
                resume: None,
                prompt: Some("Reply with just the word OK.".to_owned()),
                link: None,
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            },
            None,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let records = loop {
        let records = fixture
            .registry
            .thread(info.id)
            .unwrap()
            .history(u64::MAX, 512)
            .unwrap()
            .records;
        if finished(&records) == 1 || Instant::now() > deadline {
            break records;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let text: String = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::TextDelta(text) | ThreadEvent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finished(&records), 1, "{records:#?}");
    assert!(text.contains("OK"), "{records:#?}");
}

/// What a terminal shows, one line per row.
fn screen(fixture: &Fixture, terminal: SessionId) -> String {
    use crate::session::{AttachmentEvent, AttachmentId, SessionCommand};
    let id = AttachmentId(u64::MAX - 1);
    let (sink, events) = mpsc::channel();
    let Some(handle) = fixture.registry.handle(terminal) else {
        return String::new();
    };
    let _ = handle.send(SessionCommand::AttachWithoutResize {
        id,
        channel: muxy_protocol::ChannelId(u32::MAX - 1),
        watching: true,
        sink: sink.into(),
    });
    let text = match events.recv_timeout(Duration::from_secs(5)) {
        Ok(AttachmentEvent::Snapshot { snapshot, .. }) => snapshot
            .rows
            .iter()
            .map(|row| {
                row.runs
                    .iter()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let _ = handle.send(SessionCommand::Detach(id));
    text
}

/// Answers what an agent asks before its first prompt: whether the test
/// folder is trusted (Claude Code offers "No" first, Codex "Yes"), and a
/// fresh config folder's first-run notes.
fn pass_first_questions(fixture: &Fixture, terminal: SessionId, typing: &dyn Fn(&[u8])) {
    for _ in 0..8 {
        let shown = screen(fixture, terminal);
        eprintln!("before the prompt:\n{shown}");
        if shown.contains("No, exit") {
            typing(b"\x1b[B");
            std::thread::sleep(Duration::from_millis(500));
        }
        let asking = [
            "trust",
            "press enter",
            "enter to confirm",
            "enter to continue",
            "text style",
        ];
        if !asking
            .iter()
            .any(|question| shown.to_lowercase().contains(question))
        {
            return;
        }
        typing(b"\r");
        std::thread::sleep(Duration::from_secs(4));
    }
}

/// Hands a real agent's thread to a terminal and back, for checking an
/// agent update by hand:
/// `ATUR_REAL_AGENT=codex cargo test -p muxy-server real_agent_through_a_terminal -- --ignored --nocapture`
/// (also `claude` or `zai`). The terminal's turn is typed into the agent's
/// own interface, so the thread must know both words afterwards.
#[test]
#[ignore = "starts a real agent"]
#[allow(clippy::too_many_lines, reason = "one scenario against a real agent")]
fn real_agent_through_a_terminal() {
    let agent = match std::env::var("ATUR_REAL_AGENT").as_deref() {
        Ok("claude") => AgentProvider::Claude,
        Ok("zai") => AgentProvider::Zai,
        _ => AgentProvider::Codex,
    };
    let fixture = Fixture::memory();
    *fixture
        .registry
        .threads
        .agents
        .fake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    let thread_turns = |id: SessionId, turns: usize| {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let records = fixture
                .registry
                .thread(id)
                .unwrap()
                .history(u64::MAX, 512)
                .unwrap()
                .records;
            if finished(&records) >= turns || Instant::now() > deadline {
                return records;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let info = fixture
        .registry
        .start_thread(
            &StartThread {
                plan: false,
                project: fixture.registry.home_project(),
                operation: OperationId::new(),
                directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
                agent,
                model: None,
                access: AgentAccess::Ask,
                resume: None,
                prompt: Some("Remember the word kiwi. Reply ok.".to_owned()),
                link: None,
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            },
            None,
        )
        .unwrap();
    let records = thread_turns(info.id, 1);
    assert_eq!(finished(&records), 1, "{records:#?}");

    let terminal = fixture
        .registry
        .open_thread_in_terminal(info.id, None)
        .unwrap();
    let state = |session| {
        fixture
            .registry
            .activity
            .snapshot()
            .agents
            .into_iter()
            .find(|agent| agent.session == session)
            .map(|agent| agent.state)
    };
    let wait_for = |what: &str, seconds: u64, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    wait_for("the agent in the terminal", 60, &|| {
        fixture.registry.activity.provider(terminal.id).is_some()
    });
    eprintln!(
        "terminal agent: {:?}",
        fixture.registry.activity.provider(terminal.id)
    );
    let typing = |bytes: &[u8]| {
        fixture
            .registry
            .handle(terminal.id)
            .unwrap()
            .send(crate::session::SessionCommand::Input(bytes.to_vec()))
            .unwrap();
    };
    std::thread::sleep(Duration::from_secs(8));
    pass_first_questions(&fixture, terminal.id, &typing);
    typing(b"Also remember the word mango. Reply ok.");
    std::thread::sleep(Duration::from_secs(1));
    typing(b"\r");
    let started = Instant::now() + Duration::from_secs(60);
    while state(terminal.id) != Some(AgentState::Working) {
        assert!(
            Instant::now() < started,
            "the terminal's turn didn't start:\n{}",
            screen(&fixture, terminal.id)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    wait_for("the terminal's turn to end", 180, &|| {
        state(terminal.id) != Some(AgentState::Working)
    });
    std::thread::sleep(Duration::from_secs(2));
    eprintln!("terminal:\n{}", screen(&fixture, terminal.id));

    let back = fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap();
    assert_eq!(back.id, info.id);
    fixture
        .registry
        .thread(info.id)
        .unwrap()
        .prompt("Which two words did I ask you to remember? Reply with just the words.")
        .unwrap();
    let records = thread_turns(info.id, 2);
    assert_eq!(finished(&records), 2, "{records:#?}");
    let last_prompt = records
        .iter()
        .rposition(|record| matches!(record.event, ThreadEvent::Prompt(_)))
        .unwrap();
    let answer: String = records[last_prompt..]
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::TextDelta(text) | ThreadEvent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<String>()
        .to_lowercase();
    eprintln!("answer: {answer}");
    assert!(answer.contains("kiwi"), "{records:#?}");
    assert!(answer.contains("mango"), "{records:#?}");
}

/// Continues an agent started by hand in a terminal as a thread:
/// `ATUR_REAL_AGENT=codex cargo test -p muxy-server real_terminal_becomes_a_thread -- --ignored --nocapture`
/// (also `claude`). Run it outside an agent's own session, whose
/// environment tells a child Claude Code not to save its transcript.
#[test]
#[ignore = "starts a real agent"]
#[allow(clippy::too_many_lines, reason = "one scenario against a real agent")]
fn real_terminal_becomes_a_thread() {
    let (agent, command) = match std::env::var("ATUR_REAL_AGENT").as_deref() {
        Ok("claude") => (
            AgentProvider::Claude,
            "claude 'Remember the word kiwi. Reply ok.'\r",
        ),
        _ => (
            AgentProvider::Codex,
            "codex -a on-request -s workspace-write 'Remember the word kiwi. Reply ok.'\r",
        ),
    };
    let fixture = Fixture::memory();
    *fixture
        .registry
        .threads
        .agents
        .fake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    let terminal = fixture
        .registry
        .create(
            &fixture.root,
            muxy_protocol::Size {
                cols: 100,
                rows: 30,
            },
        )
        .unwrap();
    let typing = |bytes: &[u8]| {
        fixture
            .registry
            .handle(terminal.id)
            .unwrap()
            .send(crate::session::SessionCommand::Input(bytes.to_vec()))
            .unwrap();
    };
    std::thread::sleep(Duration::from_secs(2));
    typing(command.as_bytes());
    let state = |session| {
        fixture
            .registry
            .activity
            .snapshot()
            .agents
            .into_iter()
            .find(|agent| agent.session == session)
            .map(|agent| agent.state)
    };
    std::thread::sleep(Duration::from_secs(8));
    pass_first_questions(&fixture, terminal.id, &typing);
    // A quick turn can end between two looks; then it is over after a while.
    let typed = Instant::now();
    let deadline = typed + Duration::from_secs(120);
    let mut worked = false;
    loop {
        let now = state(terminal.id);
        worked |= now == Some(AgentState::Working);
        if (worked || typed.elapsed() > Duration::from_secs(30)) && now != Some(AgentState::Working)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the terminal's turn didn't end:\n{}",
            screen(&fixture, terminal.id)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_secs(2));
    eprintln!("terminal:\n{}", screen(&fixture, terminal.id));
    assert_eq!(fixture.registry.activity.provider(terminal.id), Some(agent));
    // Its session is told from others by what its process says.
    let process = super::process::find(
        &fixture.registry.catalog.identity().to_string(),
        terminal.id,
        agent,
    )
    .unwrap();
    assert!(process.started.is_some() && process.var("HOME").is_some());

    let info = fixture
        .registry
        .thread_from_terminal(terminal.id, None)
        .unwrap();
    assert!(fixture.registry.handle(terminal.id).is_none());
    let thread = fixture.registry.thread(info.id).unwrap();
    let asked = Instant::now();
    let mut turns = 0;
    let records = loop {
        thread
            .prompt("Which word did I ask you to remember? Reply with just the word.")
            .unwrap();
        turns += 1;
        let records = fixture.wait(info.id, |records| finished(records) >= turns);
        let failed = matches!(
            records.iter().rev().find_map(|record| match &record.event {
                ThreadEvent::TurnFinished(finished) => Some(&finished.outcome),
                _ => None,
            }),
            Some(muxy_protocol::TurnOutcome::Failed(_))
        );
        if !failed || asked.elapsed() > Duration::from_secs(120) {
            eprintln!("answered after {:?}, {turns} tries", asked.elapsed());
            break records;
        }
        // Codex's shared background server holds the thread for a while
        // after the terminal's `codex` ended; the next prompt tries again.
        std::thread::sleep(Duration::from_secs(5));
    };
    let answer: String = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::TextDelta(text) | ThreadEvent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<String>()
        .to_lowercase();
    eprintln!("answer: {answer}");
    assert!(answer.contains("kiwi"), "{records:#?}");
}

/// The real Claude Code takes a turn of its own when a background command
/// ends, keeps running through a settings change meanwhile, and restarts for
/// it afterwards.
#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn real_agent_goes_on_after_background_work() {
    let fixture = Fixture::memory();
    *fixture
        .registry
        .threads
        .agents
        .fake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    let request = StartThread {
        plan: false,
        project: fixture.registry.home_project(),
        operation: OperationId::new(),
        directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
        agent: AgentProvider::Claude,
        model: Some("haiku".to_owned()),
        access: AgentAccess::Full,
        resume: None,
        prompt: Some(
            "Run `sleep 12; echo kiwi` with the Bash tool and run_in_background true, then end your turn at once with the word STARTED. Do not wait for it. When it ended, read its output and reply with the word it printed."
                .to_owned(),
        ),
        link: None,
        effort: None,
        fast: false,
        images: Vec::new(),
        origin: None,
    };
    let info = fixture.registry.start_thread(&request, None).unwrap();
    let thread = fixture.registry.thread(info.id).unwrap();
    let wait = |turns: usize| {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let records = thread.history(u64::MAX, 512).unwrap().records;
            if finished(&records) >= turns || Instant::now() > deadline {
                assert!(finished(&records) >= turns, "{records:#?}");
                break records;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait(1);
    let shown = thread.info();
    assert_eq!((shown.state, shown.background.count), (AgentState::Done, 1));
    thread
        .configure(muxy_protocol::ThreadSettings {
            effort: Some("low".to_owned()),
            ..shown.settings.unwrap()
        })
        .unwrap();
    assert!(thread.has_agent());
    let records = wait(2);
    eprintln!("{:#?}", kinds(&records));
    let refused = records
        .iter()
        .any(|record| matches!(record.event, ThreadEvent::Warning(_)));
    assert!(!refused, "{records:#?}");
    until("the agent restarts for the settings", || {
        !thread.has_agent()
    });
    thread.prompt("Which word was it? Just the word.").unwrap();
    let records = wait(3);
    let said = records.iter().rev().find_map(|record| match &record.event {
        ThreadEvent::Text(text) => Some(text.text.to_lowercase()),
        _ => None,
    });
    assert!(
        said.is_some_and(|said| said.contains("kiwi")),
        "{records:#?}"
    );
}

/// A stopped server leaves nothing of the real Claude Code running, and the
/// session goes on in the next one.
#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn real_agent_ends_its_background_command_with_the_server() {
    // Told from any other by its odd length.
    let command = format!("sleep 9{}", std::process::id());
    let running = || {
        let found = std::process::Command::new("pgrep")
            .args(["-f", &command])
            .output()
            .unwrap();
        found.status.success()
    };
    let real = |fixture: &Fixture| {
        *fixture
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    };
    let wait = |thread: &super::live::Thread, turns: usize| {
        let deadline = Instant::now() + Duration::from_secs(90);
        while finished(&thread.history(u64::MAX, 512).unwrap().records) < turns {
            assert!(Instant::now() < deadline, "no turn {turns}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let root = temp_root();
    let id = {
        let mut fixture = Fixture::persistent(root.clone());
        real(&fixture);
        let request = StartThread {
            plan: false,
            project: fixture.registry.home_project(),
            operation: OperationId::new(),
            directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
            agent: AgentProvider::Claude,
            model: Some("haiku".to_owned()),
            access: AgentAccess::Full,
            resume: None,
            prompt: Some(format!(
                "Remember the word kiwi. Run `{command}` with the Bash tool and run_in_background true, then end your turn at once with the word STARTED."
            )),
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: None,
        };
        let info = fixture.registry.start_thread(&request, None).unwrap();
        let thread = fixture.registry.thread(info.id).unwrap();
        wait(&thread, 1);
        assert_eq!(thread.info().background.count, 1);
        assert!(running());
        let started = Instant::now();
        fixture.registry.shutdown();
        eprintln!("stopped after {:?}", started.elapsed());
        assert!(!running(), "the command outlived the server");
        let records = thread.history(u64::MAX, 512).unwrap().records;
        assert!(warned(&records, "1 background task ended with the agent"));
        fixture.keep = true;
        info.id
    };
    let fixture = Fixture::persistent(root);
    real(&fixture);
    let thread = fixture.registry.thread(id).unwrap();
    thread
        .prompt("Which word did I ask you to remember? Just the word.")
        .unwrap();
    wait(&thread, 2);
    let records = thread.history(u64::MAX, 512).unwrap().records;
    let said = records.iter().rev().find_map(|record| match &record.event {
        ThreadEvent::Text(text) => Some(text.text.to_lowercase()),
        _ => None,
    });
    assert!(
        said.is_some_and(|said| said.contains("kiwi")),
        "{records:#?}"
    );
}

fn issue(number: u32) -> ThreadLink {
    ThreadLink {
        label: format!("ATUR-{number}"),
        title: format!("Issue {number}"),
        url: format!("https://app.diatur.com/atur/issues/{number}"),
    }
}

/// Opens a channel of the thread and returns what the reply says of it.
fn opened(
    fixture: &Fixture,
    id: SessionId,
    outbox: &Arc<Outbox>,
    channel: muxy_protocol::ChannelId,
) -> muxy_protocol::ThreadInfo {
    fixture
        .registry
        .thread(id)
        .unwrap()
        .open(outbox, channel, RequestId(1), 10, None)
        .unwrap();
    let (_, message) = next(outbox);
    let Message::Reply {
        body: ReplyBody::Agent(AgentReply::Opened(opened)),
        ..
    } = message
    else {
        panic!("expected the Opened reply, got {message:?}");
    };
    opened.info
}

#[test]
fn a_thread_keeps_its_link_and_tells_open_channels_when_it_changes() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start_request(AgentProvider::Antigravity, None, Some(issue(11)));
        // The agent reports ready on its own time; wait so it can't land
        // between the links.
        fixture.wait(info.id, |records| {
            records
                .iter()
                .any(|record| matches!(record.event, ThreadEvent::Ready(_)))
        });
        let outbox = Arc::new(Outbox::new(Arc::default()));
        let channel = muxy_protocol::ChannelId(3);
        assert_eq!(
            opened(&fixture, info.id, &outbox, channel).link,
            Some(issue(11))
        );

        let thread = fixture.registry.thread(info.id).unwrap();
        thread.set_link(Some(issue(12))).unwrap();
        // The link it has already: nothing to tell.
        thread.set_link(Some(issue(12))).unwrap();
        thread.set_link(None).unwrap();
        thread.set_link(Some(issue(13))).unwrap();
        let mut links = Vec::new();
        while links.len() < 3 {
            let (on, message) = next(&outbox);
            assert_eq!(on, channel);
            let Message::ThreadRecords(records) = message else {
                panic!("expected records, got {message:?}");
            };
            outbox.ack(channel, records.last().unwrap().seq);
            links.extend(records.into_iter().filter_map(|record| match record.event {
                ThreadEvent::Linked(linked) => Some(linked.link),
                _ => None,
            }));
        }
        assert_eq!(links, [Some(issue(12)), None, Some(issue(13))]);
        assert_eq!(
            opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(4)).link,
            Some(issue(13))
        );
        fixture.keep = true;
        info
    };

    let fixture = Fixture::persistent(root);
    let outbox = Arc::new(Outbox::new(Arc::default()));
    assert_eq!(
        opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(5)).link,
        Some(issue(13))
    );
    let records = fixture.wait(info.id, |_| true);
    assert_eq!(kinds(&records), ["ready", "linked", "unlinked", "linked"]);

    // A `meta.json` saved before links has none.
    let path = fixture.registry.threads.folder(info.id).join("meta.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("link");
    let old: super::Meta = serde_json::from_value(saved).unwrap();
    assert_eq!(old.link, None);

    fixture
        .registry
        .thread(info.id)
        .unwrap()
        .set_link(None)
        .unwrap();
    assert_eq!(
        opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(6)).link,
        None
    );
}

fn titles(records: &[ThreadRecord]) -> Vec<&str> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Title(title) => Some(title.text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_renamed_thread_keeps_the_users_title_over_the_agents_and_across_restarts() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start(Some("Say hello"));
        fixture.wait(info.id, |records| finished(records) == 1);
        let outbox = Arc::new(Outbox::new(Arc::default()));
        let channel = muxy_protocol::ChannelId(3);
        assert_eq!(
            opened(&fixture, info.id, &outbox, channel).title,
            "Say hello"
        );

        let thread = fixture.registry.thread(info.id).unwrap();
        thread.set_title("  Fix the login  ").unwrap();
        // The title it has: nothing to tell.
        thread.set_title("Fix the login").unwrap();
        let (on, message) = next(&outbox);
        assert_eq!(on, channel);
        let Message::ThreadRecords(records) = message else {
            panic!("expected records, got {message:?}");
        };
        assert_eq!(titles(&records), ["Fix the login"]);

        // The agent names the thread in its next turn: the user's title stays.
        thread.prompt("retitle").unwrap();
        let records = fixture.wait(info.id, |records| finished(records) == 2);
        assert_eq!(titles(&records), ["Fix the login"]);
        let listed = fixture.registry.list_threads();
        assert_eq!(
            listed
                .iter()
                .find(|entry| entry.session == info.id)
                .unwrap()
                .title,
            "Fix the login"
        );
        assert_eq!(
            opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(4)).title,
            "Fix the login"
        );
        fixture.keep = true;
        info
    };

    // The flag is saved: after a restart the agent still doesn't win.
    let fixture = Fixture::persistent(root);
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt("retitle").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 3);
    assert_eq!(titles(&records), ["Fix the login"]);
    let outbox = Arc::new(Outbox::new(Arc::default()));
    assert_eq!(
        opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(5)).title,
        "Fix the login"
    );
}

#[test]
fn an_agents_title_names_a_thread_nobody_renamed() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("retitle"));
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert_eq!(titles(&records), ["Agent title"]);
    let listed = fixture.registry.list_threads();
    assert_eq!(
        listed
            .iter()
            .find(|entry| entry.session == info.id)
            .unwrap()
            .title,
        "Agent title"
    );
}

#[test]
fn a_thread_keeps_the_automation_that_started_it_across_restarts() {
    let root = temp_root();
    let origin = muxy_protocol::ThreadOrigin {
        label: "Nightly check".to_owned(),
        trigger: "schedule".to_owned(),
        url: Some("https://app.diatur.com/automations".to_owned()),
    };
    let (marked, plain) = {
        let mut fixture = Fixture::persistent(root.clone());
        let marked =
            fixture.start_marked(AgentProvider::Antigravity, None, None, Some(origin.clone()));
        let plain = fixture.start(None);
        let outbox = Arc::new(Outbox::new(Arc::default()));
        assert_eq!(
            opened(&fixture, marked.id, &outbox, muxy_protocol::ChannelId(3)).origin,
            Some(origin.clone())
        );
        assert_eq!(
            opened(&fixture, plain.id, &outbox, muxy_protocol::ChannelId(4)).origin,
            None
        );
        fixture.keep = true;
        (marked, plain)
    };

    let fixture = Fixture::persistent(root);
    let outbox = Arc::new(Outbox::new(Arc::default()));
    assert_eq!(
        opened(&fixture, marked.id, &outbox, muxy_protocol::ChannelId(5)).origin,
        Some(origin)
    );
    assert_eq!(
        opened(&fixture, plain.id, &outbox, muxy_protocol::ChannelId(6)).origin,
        None
    );
    // A thread nobody marked writes no origin, and a `meta.json` saved
    // before origins reads as having none.
    let path = fixture.registry.threads.folder(plain.id).join("meta.json");
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("origin").is_none());
    let old: super::Meta = serde_json::from_value(saved).unwrap();
    assert_eq!(old.origin, None);
}

/// The PNG the stand-in agent's "shot" reads, as base64.
const SHOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==";

fn images(records: &[ThreadRecord]) -> Vec<muxy_protocol::ImageEvent> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Image(image) => Some(image.clone()),
            _ => None,
        })
        .collect()
}

fn blob_files(fixture: &Fixture) -> usize {
    fs::read_dir(fixture.registry.threads.root.join("blobs")).map_or(0, Iterator::count)
}

/// Every byte under `folder`, for looking for image data.
fn all_bytes(folder: &std::path::Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            bytes.extend(all_bytes(&path));
        } else {
            bytes.extend(fs::read(&path).unwrap());
        }
    }
    bytes
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[test]
fn a_screenshot_is_stored_once_as_webp_and_records_hold_no_image_data() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("take a shot"));
    fixture.wait(info.id, |records| finished(records) == 1);
    fixture
        .registry
        .thread(info.id)
        .unwrap()
        .prompt("the same shot again")
        .unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let images = images(&records);
    assert_eq!(images.len(), 2, "{records:#?}");
    assert_eq!(images[0].hash, images[1].hash);
    assert!(images[0].item.starts_with("shot-"));
    assert_eq!((images[0].width, images[0].height), (2, 2));
    // One WebP and one thumbnail for both.
    assert_eq!(blob_files(&fixture), 2);

    // Neither the base64 nor the PNG bytes are in the thread's records.
    let folder = fixture.registry.threads.folder(info.id);
    let stored = all_bytes(&folder);
    assert!(!contains(&stored, &SHOT.as_bytes()[..24]));
    assert!(!contains(&stored, b"\x89PNG"));

    // Clients read it, and its thumbnail, as WebP.
    let image = &images[0];
    let thumbnail = fixture
        .registry
        .thread_image(info.id, &image.hash, true, 0)
        .unwrap();
    assert_eq!(thumbnail.total, image.thumbnail_size);
    assert_eq!(thumbnail.bytes.len() as u64, image.thumbnail_size);
    assert_eq!(&thumbnail.bytes[8..12], b"WEBP");
    let tail = fixture
        .registry
        .thread_image(info.id, &image.hash, false, image.size - 3)
        .unwrap();
    assert_eq!(
        (tail.offset, tail.total, tail.bytes.len()),
        (image.size - 3, image.size, 3)
    );
    let past = fixture
        .registry
        .thread_image(info.id, &image.hash, false, image.size + 10)
        .unwrap();
    assert_eq!((past.offset, past.bytes.len()), (image.size, 0));

    // Only threads whose records refer to it read it.
    let other = fixture.start(None);
    let error = fixture
        .registry
        .thread_image(other.id, &image.hash, false, 0)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::SavedContentUnavailable);
    let error = fixture
        .registry
        .thread_image(info.id, &"0".repeat(64), false, 0)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::SavedContentUnavailable);
}

#[test]
fn discarding_the_last_thread_that_shows_an_image_deletes_it() {
    let fixture = Fixture::memory();
    let first = fixture.start(Some("shot"));
    let second = fixture.start(Some("shot"));
    let third = fixture.start(Some("other-shot"));
    let hash = |id| {
        images(&fixture.wait(id, |records| finished(records) == 1))[0]
            .hash
            .clone()
    };
    let (shared, own) = (hash(first.id), hash(third.id));
    assert_eq!(hash(second.id), shared);
    assert_ne!(shared, own);
    assert_eq!(blob_files(&fixture), 4);

    fixture.registry.discard(first.id).unwrap();
    assert!(fixture.registry.threads.images().stored(&shared));
    fixture.registry.discard(second.id).unwrap();
    assert!(!fixture.registry.threads.images().stored(&shared));
    assert!(fixture.registry.threads.images().stored(&own));
    assert_eq!(blob_files(&fixture), 2);
}

#[test]
fn the_sweep_deletes_images_no_thread_lists() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("shot"));
    let kept = images(&fixture.wait(info.id, |records| finished(records) == 1))[0]
        .hash
        .clone();
    // Left by a crash between storing an image and listing it.
    let blobs = fixture.registry.threads.root.join("blobs");
    let orphan = "ab".repeat(32);
    fs::write(blobs.join(format!("{orphan}.webp")), b"RIFF").unwrap();
    fs::write(blobs.join(format!("{orphan}.thumb.webp")), b"RIFF").unwrap();

    let images = fixture.registry.threads.images();
    images.sweep();
    assert_eq!(
        blob_files(&fixture),
        4,
        "young images wait for the grace time"
    );
    images.sweep_older_than(Duration::ZERO);
    assert_eq!(blob_files(&fixture), 2);
    assert!(images.stored(&kept));
}

/// A real agent reads a screenshot: the thread records one image, stores one
/// WebP and one thumbnail, and keeps no image data in its records. Run with
/// `ATUR_REAL_AGENT=claude cargo test -p muxy-server --lib
/// real_agent_reads_a_screenshot -- --ignored` (Codex and Antigravity may
/// not read images through a tool).
#[test]
#[ignore = "starts a real agent"]
fn real_agent_reads_a_screenshot() {
    /// 64×32: the left half red, the right half blue.
    const RED_BLUE: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x40\x00\x00\x00\x20\x08\x02\x00\x00\x00\x2d\xff\xe9\xd3\x00\x00\x00\x3b\x49\x44\x41\x54\x78\xda\xed\xcf\x31\x0d\x00\x00\x0c\xc3\xb0\xc1\x19\x7f\x3c\x05\x33\x0c\x3b\xfa\x59\xca\x1d\xc9\x93\xdd\x6a\xe5\x7d\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xe0\xdb\x01\xb8\xc4\x60\x88\x09\x3f\x90\x5b\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
    let agent = match std::env::var("ATUR_REAL_AGENT").as_deref() {
        Ok("codex") => AgentProvider::Codex,
        Ok("agy") => AgentProvider::Antigravity,
        _ => AgentProvider::Claude,
    };
    let fixture = Fixture::memory();
    *fixture
        .registry
        .threads
        .agents
        .fake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    fs::write(fixture.root.join("shot.png"), RED_BLUE).unwrap();
    let info = fixture
        .registry
        .start_thread(
            &StartThread {
                plan: false,
                project: fixture.registry.home_project(),
                operation: OperationId::new(),
                directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
                agent,
                model: None,
                access: AgentAccess::AcceptEdits,
                resume: None,
                prompt: Some(
                    "Open the image file shot.png in this folder with your file reading tool \
                     and tell me its two colours, in two words."
                        .to_owned(),
                ),
                link: None,
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            },
            None,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(180);
    let records = loop {
        let thread = fixture.registry.thread(info.id).unwrap();
        let records = thread.history(u64::MAX, 512).unwrap().records;
        // Reading a file in the project needs no approval; answer any anyway.
        for record in &records {
            if let ThreadEvent::ApprovalRequested(approval) = &record.event {
                let _ = thread.answer(&approval.id, AgentDecision::Allow);
            }
        }
        if finished(&records) == 1 || Instant::now() > deadline {
            break records;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(finished(&records), 1, "{records:#?}");
    let images = images(&records);
    assert_eq!(images.len(), 1, "{records:#?}");
    assert_eq!((images[0].width, images[0].height), (64, 32));
    assert_eq!(blob_files(&fixture), 2);
    let stored = all_bytes(&fixture.registry.threads.folder(info.id));
    assert!(!contains(&stored, b"iVBORw0KGgo"));
    assert!(!contains(&stored, b"\x89PNG"));
    let thumbnail = fixture
        .registry
        .thread_image(info.id, &images[0].hash, true, 0)
        .unwrap();
    assert_eq!(&thumbnail.bytes[8..12], b"WEBP");
    let text: String = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::TextDelta(text) | ThreadEvent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<String>()
        .to_lowercase();
    eprintln!("the agent said: {text}");
    assert!(
        text.contains("red") && text.contains("blue"),
        "{records:#?}"
    );
}

/// A T3 Code conversation continues as a thread: its Claude session is
/// resumed from the config folder its file is in, its earlier turns come
/// first, it keeps full access, and importing it again finds that thread.
#[test]
fn a_t3_code_conversation_continues_as_a_thread() {
    let fixture = Fixture::memory();
    let native = "5ca11941-b34c-4721-8ab8-1aa868bf200b";
    let config = fixture.root.join("claude-hub");
    let project = config
        .join("projects")
        .join(discover::claude_project(&fixture.root));
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(format!("{native}.jsonl")),
        [
            r#"{"type":"user","timestamp":"2026-12-01T10:00:00.000Z","message":{"content":"Fix the bug"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:09.000Z","message":{"content":[{"type":"text","text":"Fixed it."}]}}"#,
        ]
        .join("\n"),
    )
    .unwrap();
    *fixture
        .registry
        .threads
        .agents
        .places
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(discover::Places {
        claude: vec![discover::ClaudePlace {
            provider: AgentProvider::Claude,
            home: discover::AgentHome::Folder(config.clone()),
            folder: config.clone(),
        }],
        codex: None,
    });
    let database = t3_database(&fixture.root, native);
    *fixture
        .registry
        .threads
        .t3_database
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(database);

    let listed = fixture.registry.importable_threads().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Fix the bug");
    assert_eq!(listed[0].thread, None);
    let request = muxy_protocol::ImportThread {
        project: fixture.registry.home_project(),
        operation: OperationId::new(),
        source: "t1".to_owned(),
    };
    let info = fixture.registry.import_thread(&request, None).unwrap();
    // Its agent starts at the first prompt; until then it is saved.
    assert_eq!(
        fixture.registry.catalog.session_status(info.id),
        Some(SessionStatus::Ended)
    );
    let before = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(!kinds(&before).contains(&"ready"));
    fixture
        .registry
        .thread(info.id)
        .unwrap()
        .prompt("go on")
        .unwrap();
    let records = fixture.wait(info.id, |records| kinds(records).contains(&"ready"));
    assert!(matches!(
        &records[0].event,
        ThreadEvent::Prompt(prompt) if prompt.text == "Fix the bug"
    ));
    assert!(matches!(
        &records[1].event,
        ThreadEvent::Text(text) if text.text == "Fixed it."
    ));
    assert!(records.iter().any(|record| matches!(
        &record.event,
        ThreadEvent::Ready(ready) if ready.agent_session == native
    )));
    let meta: super::Meta = serde_json::from_slice(
        &fs::read(fixture.registry.threads.folder(info.id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta.home, Some(discover::AgentHome::Folder(config)));
    assert_eq!(meta.access, AgentAccess::Full);
    assert_eq!(meta.title, "Fix the bug");

    assert_eq!(
        fixture.registry.importable_threads().unwrap()[0].thread,
        Some(info.id)
    );
    let again = muxy_protocol::ImportThread {
        operation: OperationId::new(),
        ..request
    };
    assert_eq!(
        fixture.registry.import_thread(&again, None).unwrap().id,
        info.id
    );
    let missing = muxy_protocol::ImportThread {
        operation: OperationId::new(),
        source: "nope".to_owned(),
        ..again
    };
    assert!(fixture.registry.import_thread(&missing, None).is_err());
}

/// A T3 Code database with one Claude conversation, `t1`, in `root`.
fn t3_database(root: &std::path::Path, native: &str) -> PathBuf {
    let database = root.join("statev2.sqlite");
    let writer = rusqlite::Connection::open(&database).unwrap();
    writer
        .execute_batch(&format!(
            "CREATE TABLE orchestration_v2_projection_threads (
                 thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
                 active_provider_thread_id TEXT, updated_at TEXT, deleted_at TEXT,
                 archived_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_provider_threads (
                 provider_thread_id TEXT PRIMARY KEY, payload_json TEXT);
             CREATE TABLE projection_projects (
                 project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
                 favicon_path TEXT, deleted_at TEXT, archived_at TEXT);
             INSERT INTO projection_projects VALUES
                 ('p1', 'atur', '{root}', 'icon.svg', NULL, NULL);
             INSERT INTO orchestration_v2_projection_threads VALUES
                 ('t1', 'p1', 'Fix the bug', 'pt1', '2026-12-01T10:00:09.000Z', NULL, NULL, '{{}}');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
                 ('pt1', '{{\"driver\":\"claudeAgent\",\"nativeThreadRef\":{{\"nativeId\":\"{native}\"}}}}');",
            root = root.display()
        ))
        .unwrap();
    drop(writer);
    database
}

/// Importing everything adds T3 Code's project, named and with its icon,
/// and continues its conversation there without starting the agent; doing it
/// again adds nothing.
#[test]
fn importing_everything_adds_projects_and_their_conversations() {
    let fixture = Fixture::memory();
    let native = "7e1f8b4f-2222-4333-8444-a55566667777";
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(
        work.join("icon.svg"),
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect width="16" height="16" fill="#00ff00"/></svg>"##,
    )
    .unwrap();
    let config = fixture.root.join("claude-hub");
    let sessions = config
        .join("projects")
        .join(discover::claude_project(&work));
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join(format!("{native}.jsonl")),
        r#"{"type":"user","timestamp":"2026-12-01T10:00:00.000Z","message":{"content":"Ship it"}}"#,
    )
    .unwrap();
    *fixture
        .registry
        .threads
        .agents
        .places
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(discover::Places {
        claude: vec![discover::ClaudePlace {
            provider: AgentProvider::Claude,
            home: discover::AgentHome::Folder(config.clone()),
            folder: config,
        }],
        codex: None,
    });
    *fixture
        .registry
        .threads
        .t3_database
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(t3_database(&work, native));

    let summary = fixture.registry.import_all().unwrap();
    assert_eq!(
        summary,
        muxy_protocol::ImportSummary {
            projects: 1,
            threads: 1,
            ..Default::default()
        }
    );
    let added = fixture
        .registry
        .catalog
        .projects()
        .into_iter()
        .find(|project| !project.home)
        .unwrap();
    assert_eq!(added.name, "atur");
    assert_eq!(added.directory.0, work.as_os_str().as_encoded_bytes());
    let logo = image::load_from_memory(added.logo.as_deref().unwrap()).unwrap();
    assert_eq!((logo.width(), logo.height()), (256, 256));

    let listed = fixture.registry.importable_threads().unwrap();
    let thread = listed[0].thread.unwrap();
    assert_eq!(
        fixture
            .registry
            .catalog
            .session_info(thread)
            .unwrap()
            .project,
        added.id
    );
    assert_eq!(
        fixture.registry.catalog.session_status(thread),
        Some(SessionStatus::Ended)
    );
    let records = fixture.wait(thread, |records| finished(records) == 1);
    assert!(!kinds(&records).contains(&"ready"), "no agent started");
    // Listed with the time of its last message in T3 Code, not the import's.
    let listed = fixture.registry.list_threads();
    let entry = listed.iter().find(|entry| entry.session == thread).unwrap();
    assert_eq!(entry.project, added.id);
    assert_eq!(entry.state, AgentState::Idle);
    assert_eq!(
        entry.updated,
        records.iter().map(|record| record.time).max().unwrap()
    );
    assert!(entry.updated < now_ms() - 3_600_000);

    assert_eq!(
        fixture.registry.import_all().unwrap(),
        muxy_protocol::ImportSummary::default()
    );
    assert_eq!(fixture.registry.catalog.projects().len(), 2);

    a_second_import_fills_in_what_is_missing(&fixture, added.id);
}

/// A project without a logo gets the icon; running conversations stay in
/// T3 Code and archived ones are left out.
fn a_second_import_fills_in_what_is_missing(fixture: &Fixture, added: muxy_protocol::ProjectId) {
    fixture
        .registry
        .mutate_project(&muxy_protocol::ProjectIntent {
            operation: OperationId::new(),
            mutation: muxy_protocol::ProjectMutation::Patch {
                project: added,
                patch: muxy_protocol::ProjectPatch::Logo(None),
            },
        })
        .unwrap();
    let database = fixture.root.join("work/statev2.sqlite");
    let writer = rusqlite::Connection::open(&database).unwrap();
    writer
        .execute_batch(
            "INSERT INTO orchestration_v2_projection_threads VALUES
                 ('t2', 'p1', 'Busy', 'pt2', '2026-12-01T10:00:09.000Z', NULL, NULL, '{}'),
                 ('t3', 'p1', 'Old', 'pt3', '2026-12-01T10:00:09.000Z', NULL,
                  '2026-12-01T11:00:00.000Z', '{}');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
                 ('pt2', '{\"driver\":\"claudeAgent\",\"status\":\"active\",\"nativeThreadRef\":{\"nativeId\":\"busy-1\"}}'),
                 ('pt3', '{\"driver\":\"claudeAgent\",\"nativeThreadRef\":{\"nativeId\":\"old-1\"}}');",
        )
        .unwrap();
    drop(writer);
    assert_eq!(
        fixture.registry.import_all().unwrap(),
        muxy_protocol::ImportSummary {
            icons: 1,
            running: 1,
            ..Default::default()
        }
    );
    assert!(
        fixture
            .registry
            .catalog
            .project(added)
            .unwrap()
            .logo
            .is_some()
    );
}

/// Two imports of one conversation at the same time make one thread, which
/// remembers the conversation it continues.
#[test]
fn importing_a_conversation_twice_at_once_makes_one_thread() {
    let fixture = Fixture::memory();
    let native = "6d0f7a3e-1111-4222-8333-944455556666";
    let config = fixture.root.join("claude-hub");
    let project = config
        .join("projects")
        .join(discover::claude_project(&fixture.root));
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(format!("{native}.jsonl")), "").unwrap();
    *fixture
        .registry
        .threads
        .agents
        .places
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(discover::Places {
        claude: vec![discover::ClaudePlace {
            provider: AgentProvider::Claude,
            home: discover::AgentHome::Folder(config.clone()),
            folder: config,
        }],
        codex: None,
    });
    *fixture
        .registry
        .threads
        .t3_database
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(t3_database(&fixture.root, native));
    let gate = Arc::new(std::sync::Barrier::new(2));
    let imports: Vec<_> = (0..2)
        .map(|_| {
            let registry = Arc::clone(&fixture.registry);
            let gate = Arc::clone(&gate);
            let project = registry.home_project();
            std::thread::spawn(move || {
                gate.wait();
                registry
                    .import_thread(
                        &muxy_protocol::ImportThread {
                            project,
                            operation: OperationId::new(),
                            source: "t1".to_owned(),
                        },
                        None,
                    )
                    .unwrap()
                    .id
            })
        })
        .collect();
    let ids: Vec<_> = imports
        .into_iter()
        .map(|import| import.join().unwrap())
        .collect();
    assert_eq!(ids[0], ids[1]);
    let meta: super::Meta = serde_json::from_slice(
        &fs::read(fixture.registry.threads.folder(ids[0]).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta.imported_from.as_deref(), Some("t1"));
}

fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// New settings stop an idle agent, so the next prompt starts it with them,
/// continuing the conversation; they are saved and told to open channels.
#[test]
fn settings_take_effect_from_the_next_turn() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start_with(AgentProvider::Claude, Some("one"));
        fixture.wait(info.id, |records| finished(records) == 1);
        let thread = fixture.registry.thread(info.id).unwrap();
        assert!(thread.has_agent());
        let settings = muxy_protocol::ThreadSettings {
            model: Some("claude-sonnet-5-5".to_owned()),
            effort: Some("high".to_owned()),
            fast: false,
            access: AgentAccess::Full,
            plan: true,
        };
        thread.configure(settings.clone()).unwrap();
        assert!(!thread.has_agent(), "the idle agent stops");
        // The same settings again: nothing to tell.
        thread.configure(settings.clone()).unwrap();
        let outbox = Arc::new(Outbox::new(Arc::default()));
        let opened = opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(3));
        assert_eq!(opened.settings, Some(settings.clone()));
        assert_eq!(opened.model.as_deref(), Some("claude-sonnet-5-5"));

        thread.prompt("two").unwrap();
        let records = fixture.wait(info.id, |records| finished(records) == 2);
        assert!(thread.has_agent(), "the next prompt starts it again");
        assert_eq!(
            kinds(&records)
                .into_iter()
                .filter(|kind| *kind == "configured")
                .count(),
            1
        );
        fixture.keep = true;
        info
    };
    let fixture = Fixture::persistent(root);
    let outbox = Arc::new(Outbox::new(Arc::default()));
    let opened = opened(&fixture, info.id, &outbox, muxy_protocol::ChannelId(4));
    let settings = opened.settings.unwrap();
    assert_eq!(
        (settings.effort.as_deref(), settings.access),
        (Some("high"), AgentAccess::Full)
    );
    // Plan mode is in the thread's meta.json and survives the reload.
    assert!(settings.plan);
    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.registry.threads.folder(info.id).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["plan"], true);
}

/// Settings changed during a turn wait for it: the agent stops once the
/// turn ends, not while it waits for an answer.
#[test]
fn settings_changed_during_a_turn_wait_for_its_end() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| {
        records
            .iter()
            .any(|r| matches!(r.event, ThreadEvent::ApprovalRequested(_)))
    });
    let thread = fixture.registry.thread(info.id).unwrap();
    let settings = muxy_protocol::ThreadSettings {
        effort: Some("high".to_owned()),
        ..muxy_protocol::ThreadSettings::default()
    };
    thread.configure(settings).unwrap();
    assert!(thread.has_agent(), "the turn goes on");
    thread.answer("p1", AgentDecision::Allow).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while thread.has_agent() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!thread.has_agent(), "the agent stops after the turn");
}

/// A prompt's images reach the agent as sent and are kept for the
/// transcript; something that isn't an image is refused.
#[test]
fn prompt_images_reach_the_agent_and_the_transcript() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("one"));
    fixture.wait(info.id, |records| finished(records) == 1);
    let thread = fixture.registry.thread(info.id).unwrap();
    let png = PNG.to_vec();
    let image = |data: Vec<u8>| muxy_protocol::PromptImage {
        // The bytes decide, not the type the app claims.
        media_type: "image/jpeg".to_owned(),
        data,
    };
    let refused = thread
        .prompt_with("x", vec![image(b"not an image".to_vec())], false)
        .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    thread.prompt_with("", vec![image(png)], false).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let prompt = records
        .iter()
        .find_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) if !prompt.images.is_empty() => Some(prompt.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(prompt.text, "");
    assert_eq!((prompt.images[0].width, prompt.images[0].height), (2, 2));
    assert!(muxy_protocol::is_blob_hash(&prompt.images[0].hash));
    // The agent says "image" when it got one.
    let replies: String = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Text(text) | ThreadEvent::TextDelta(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(replies.ends_with("image"), "{replies}");
}

/// Images the first prompt can't carry fail the start, before a thread
/// exists; an image-only first prompt names the thread after its images.
#[test]
fn a_start_with_unusable_images_fails_and_image_threads_get_a_title() {
    let fixture = Fixture::memory();
    let mut request = StartThread {
        plan: false,
        project: fixture.registry.home_project(),
        operation: OperationId::new(),
        directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
        agent: AgentProvider::Antigravity,
        model: None,
        access: AgentAccess::Ask,
        resume: None,
        prompt: Some(String::new()),
        link: None,
        effort: None,
        fast: false,
        images: vec![muxy_protocol::PromptImage {
            media_type: "image/png".to_owned(),
            data: b"not an image".to_vec(),
        }],
        origin: None,
    };
    let refused = fixture.registry.start_thread(&request, None).unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    request.operation = OperationId::new();
    request.images[0].data = PNG.to_vec();
    let info = fixture.registry.start_thread(&request, None).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(records.iter().any(|record| matches!(&record.event,
        ThreadEvent::Prompt(prompt) if prompt.images.len() == 1)));
    let title = fixture
        .registry
        .list_threads()
        .into_iter()
        .find(|listing| listing.session == info.id)
        .map(|listing| listing.title);
    assert_eq!(title.as_deref(), Some("Image"));
}

fn asked(records: &[ThreadRecord]) -> Option<String> {
    records.iter().rev().find_map(|record| match &record.event {
        ThreadEvent::ApprovalRequested(approval) => Some(approval.id.clone()),
        _ => None,
    })
}

fn last_queue(records: &[ThreadRecord]) -> Option<muxy_protocol::QueueEvent> {
    records.iter().rev().find_map(|record| match &record.event {
        ThreadEvent::Queue(queue) => Some(queue.clone()),
        _ => None,
    })
}

fn prompts(records: &[ThreadRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(prompt.text.clone()),
            _ => None,
        })
        .collect()
}

/// Prompts sent while the agent works wait in the queue, which every app
/// sees; they can be edited or removed, and run in order once the turn
/// ends.
#[test]
fn prompts_sent_during_a_turn_wait_in_the_queue() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    let records = fixture.wait(info.id, |records| asked(records).is_some());
    let approval = asked(&records).unwrap();
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt("second").unwrap();
    thread.prompt("third").unwrap();
    let records = fixture.wait(info.id, |records| {
        last_queue(records).is_some_and(|queue| queue.prompts.len() == 2)
    });
    assert_eq!(prompts(&records), ["please ask first"]);
    let queue = thread.info().queue;
    let (second, third) = (queue.prompts[0].id, queue.prompts[1].id);
    assert_eq!(queue.prompts[1].text, "third");
    thread
        .queued(
            second,
            muxy_protocol::QueueAction::Edit("second, edited".into()),
        )
        .unwrap();
    thread
        .queued(third, muxy_protocol::QueueAction::Remove)
        .unwrap();
    assert!(
        thread
            .queued(third, muxy_protocol::QueueAction::Remove)
            .is_err()
    );
    thread.answer(&approval, AgentDecision::Allow).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    assert_eq!(prompts(&records), ["please ask first", "second, edited"]);
    assert!(last_queue(&records).is_some_and(|queue| queue.prompts.is_empty()));
    assert!(thread.info().queue.prompts.is_empty());
}

/// Stopping the turn keeps the queue, paused, until the user sends again;
/// "Send" runs a queued prompt at once.
#[test]
fn stopping_pauses_the_queue_and_send_runs_a_queued_prompt() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| asked(records).is_some());
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt("later").unwrap();
    thread.interrupt().unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(last_queue(&records).is_some_and(|queue| queue.paused && queue.prompts.len() == 1));
    // Nothing more runs on its own.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        prompts(&fixture.wait(info.id, |_| true)),
        ["please ask first"]
    );
    let id = thread.info().queue.prompts[0].id;
    thread.queued(id, muxy_protocol::QueueAction::Send).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    assert_eq!(prompts(&records), ["please ask first", "later"]);
    assert!(!thread.info().queue.paused);
}

/// A steer goes into the running turn instead of the queue; an ACP agent
/// stops the turn and runs it next.
#[test]
fn a_steer_skips_the_queue() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| asked(records).is_some());
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt_with("now", Vec::new(), true).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let steered: Vec<bool> = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(prompt.steer),
            _ => None,
        })
        .collect();
    assert_eq!(steered, [false, true]);
    assert!(last_queue(&records).is_none());
}

/// A queue a stopped server held is gone: the thread says so.
#[test]
fn a_queue_lost_to_a_restart_is_reported() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        let info = fixture.start(Some("please ask first"));
        fixture.wait(info.id, |records| asked(records).is_some());
        let thread = fixture.registry.thread(info.id).unwrap();
        thread.prompt("lost").unwrap();
        thread.prompt("also lost").unwrap();
        fixture.keep = true;
        info
    };
    let fixture = Fixture::persistent(root);
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(last_queue(&records).is_some_and(|queue| queue.prompts.is_empty()));
    assert!(records.iter().any(|record| matches!(&record.event,
        ThreadEvent::Warning(warning) if warning.text.starts_with("2 queued messages"))));
}

/// The queue holds at most `MAX_QUEUED_PROMPTS` prompts.
#[test]
fn a_full_queue_refuses_more() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| asked(records).is_some());
    let thread = fixture.registry.thread(info.id).unwrap();
    for n in 0..muxy_protocol::MAX_QUEUED_PROMPTS {
        thread.prompt(&format!("queued {n}")).unwrap();
    }
    let refused = thread.prompt("one too many").unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    assert!(refused.message().contains("queue is full"));
    assert_eq!(
        thread.info().queue.prompts.len(),
        muxy_protocol::MAX_QUEUED_PROMPTS
    );
}

/// A steer with no turn running runs at once, past a stopped queue that
/// stays stopped.
#[test]
fn a_steer_without_a_turn_runs_now_and_keeps_the_queue_stopped() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("please ask first"));
    fixture.wait(info.id, |records| asked(records).is_some());
    let thread = fixture.registry.thread(info.id).unwrap();
    thread.prompt("later").unwrap();
    thread.interrupt().unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    thread.prompt_with("now", Vec::new(), true).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    assert_eq!(prompts(&records), ["please ask first", "now"]);
    let queue = thread.info().queue;
    assert!(queue.paused);
    assert_eq!(queue.prompts.len(), 1);
}

fn write_records(folder: &std::path::Path, times: &[u64], seal: bool) {
    let mut log = atur_thread_store::ThreadLog::open(folder).unwrap();
    for time in times {
        log.push(
            *time,
            ThreadEvent::Exited(muxy_protocol::ExitedEvent { code: Some(0) }),
        )
        .unwrap();
    }
    log.sync().unwrap();
    if seal {
        log.seal().unwrap();
    }
}

#[test]
fn an_imported_thread_lists_the_time_of_its_newest_record() {
    const OLD: u64 = 1_700_000_000_000;
    let root = temp_root();
    // Live records, and the same after sealing.
    for (name, seal) in [("live", false), ("sealed", true)] {
        let folder = root.join(name);
        write_records(&folder, &[OLD - 5_000, OLD], seal);
        // An import or a save rewrites meta.json today.
        fs::write(folder.join("meta.json"), b"{}").unwrap();
        fs::write(folder.join("meta.json.tmp"), b"{}").unwrap();
        assert_eq!(super::last_activity(&folder), OLD, "{name}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_thread_without_record_times_ignores_meta_json_mtime() {
    let root = temp_root();
    let folder = root.join("empty");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("meta.json"), b"{}").unwrap();
    assert_eq!(super::last_activity(&folder), 0);
    // A record-less thread with another file takes that file's time.
    fs::write(folder.join("index"), b"").unwrap();
    assert!(super::last_activity(&folder) > 0);
    fs::remove_dir_all(root).unwrap();
}

fn prompt_of(questions: Vec<atur_agent::Question>) -> atur_agent::QuestionPrompt {
    atur_agent::QuestionPrompt {
        id: atur_agent::QuestionId("q".to_owned()),
        item: None,
        questions,
    }
}

fn plain_question(options: &[&str]) -> atur_agent::Question {
    atur_agent::Question {
        header: "Pick".to_owned(),
        text: "Which?".to_owned(),
        options: options
            .iter()
            .map(|label| atur_agent::QuestionOption {
                label: (*label).to_owned(),
                description: String::new(),
            })
            .collect(),
        multi_select: false,
        allow_text: false,
    }
}

#[test]
fn too_many_questions_are_declined_rather_than_cut() {
    // The adapters answer by position: a cut list would leave the rest
    // unanswered, so the thread declines the whole request.
    let many = vec![plain_question(&["A"]); muxy_protocol::MAX_QUESTIONS + 1];
    assert_eq!(super::convert::question(prompt_of(many)), None);
    let enough = vec![plain_question(&["A"]); muxy_protocol::MAX_QUESTIONS];
    assert!(super::convert::question(prompt_of(enough)).is_some());
}

#[test]
fn a_question_left_without_options_takes_text() {
    let request = super::convert::question(prompt_of(vec![plain_question(&["", ""])]))
        .expect("the question stays");
    assert!(request.questions[0].options.is_empty());
    assert!(
        request.questions[0].allow_text,
        "else nothing could answer it"
    );
}

/// Answers Claude Code's stream-json protocol with one assistant message per
/// prompt (`uuid-1`, `uuid-2`, …, counted across starts in `$COUNT_FILE`),
/// and notes its command line in `$ARGS_FILE`. A prompt containing "hang" is
/// never answered.
const CLAUDE_TURNS: &str = r#"
echo "$0 $*" >> "$ARGS_FILE"
case "$*" in *--fork-session*) session=forked-session ;; *) session=abc-session ;; esac
while read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"subtype":"interrupt"'*)
      echo '{"type":"result","subtype":"error_during_execution","usage":{}}' ;;
    *'"type":"user"'*)
      case "$line" in *hang*) continue ;; esac
      n=$(cat "$COUNT_FILE" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$COUNT_FILE"
      printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
      printf '{"type":"assistant","uuid":"uuid-%s","message":{"id":"m%s","role":"assistant","content":[{"type":"text","text":"reply %s"}]},"parent_tool_use_id":null}\n' "$n" "$n" "$n"
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
"#;

impl Fixture {
    /// Claude Code taking turns ([`CLAUDE_TURNS`]); returns the file its
    /// command lines are noted in.
    fn fake_claude_turns(&self) -> PathBuf {
        let aux = temp_root();
        let args = aux.join("args");
        let mut spec = AgentSpec::claude(std::env::temp_dir());
        "sh".clone_into(&mut spec.program);
        spec.args = vec!["-c".to_owned(), CLAUDE_TURNS.to_owned()];
        spec.env = vec![
            ("ARGS_FILE".to_owned(), args.display().to_string()),
            (
                "COUNT_FILE".to_owned(),
                aux.join("count").display().to_string(),
            ),
        ];
        *self
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec);
        args
    }

    /// Makes the thread's folder a Git checkout.
    fn checkout(&self) {
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&self.root)
            .status()
            .unwrap();
        assert!(init.success());
    }

    fn git(&self, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
}

fn prompt_seqs(records: &[ThreadRecord]) -> Vec<u64> {
    records
        .iter()
        .filter(|record| matches!(&record.event, ThreadEvent::Prompt(prompt) if !prompt.steer))
        .map(|record| record.seq)
        .collect()
}

/// What an app would know of a prompt: the latest checkpoint for it.
fn checkpoint_of(records: &[ThreadRecord], prompt: u64) -> Option<muxy_protocol::CheckpointEvent> {
    records.iter().rev().find_map(|record| match &record.event {
        ThreadEvent::Checkpoint(checkpoint) if checkpoint.prompt == prompt => {
            Some(checkpoint.clone())
        }
        _ => None,
    })
}

fn agent_starts(args: &std::path::Path) -> Vec<String> {
    fs::read_to_string(args)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn rewinding_cuts_the_agents_session_and_restores_the_files_from_before_the_prompt() {
    let fixture = Fixture::memory();
    let args = fixture.fake_claude_turns();
    fixture.checkout();
    let a = fixture.root.join("a.txt");
    fs::write(&a, "start\n").unwrap();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    // What the agent did in turn one and two, in its own folder.
    fs::write(&a, "after one\n").unwrap();
    thread.prompt("two").unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
    fs::write(&a, "after two\n").unwrap();
    fs::write(fixture.root.join("c.txt"), "made in turn three\n").unwrap();
    thread.prompt("three").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 3);

    let seqs = prompt_seqs(&records);
    assert_eq!(seqs.len(), 3);
    // The apps are told what each prompt allows, and a finished turn can be
    // forked from.
    assert_eq!(
        checkpoint_of(&records, seqs[1]),
        Some(muxy_protocol::CheckpointEvent {
            prompt: seqs[1],
            files: true,
            rewind: true,
            fork: true,
        })
    );

    // Unknown prompts and ones nothing was kept for are refused.
    assert_eq!(
        thread.rewind(9_999, false, None).unwrap_err().code(),
        ErrorCode::BadRequest
    );

    thread
        .rewind(seqs[1], true, Some("two, edited".to_owned()))
        .unwrap();
    // The files are how they were before the second prompt.
    assert_eq!(fs::read_to_string(&a).unwrap(), "after one\n");
    assert!(!fixture.root.join("c.txt").exists());
    let records = fixture.wait(info.id, |records| finished(records) == 4);
    let rewound = records
        .iter()
        .find_map(|record| match &record.event {
            ThreadEvent::Rewound(rewound) => Some((record.seq, rewound.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!((rewound.1.to, rewound.1.files), (seqs[1], true));
    let saved = rewound.1.saved.unwrap();
    assert_eq!(
        fixture.git(&["show", &format!("{saved}:a.txt")]),
        "after two"
    );
    // The old records stay; the new prompt follows the rewind.
    assert_eq!(prompt_seqs(&records).len(), 4);
    assert!(records.iter().any(|record| record.seq == seqs[2]));
    let after = prompt_seqs(&records)[3];
    assert!(after > rewound.0);
    assert!(matches!(
        &records.iter().find(|r| r.seq == after).unwrap().event,
        ThreadEvent::Prompt(prompt) if prompt.text == "two, edited"
    ));
    // The agent started again on the same session, cut at turn one's reply.
    let starts = agent_starts(&args);
    assert!(
        starts
            .last()
            .unwrap()
            .ends_with("--resume abc-session --resume-session-at uuid-1"),
        "{starts:?}"
    );
    assert!(!starts.last().unwrap().contains("--fork-session"));
    assert_eq!(thread.info().agent_session.as_deref(), Some("abc-session"));
    // Turns after the rewind point are gone as places to go back to.
    assert_eq!(
        thread.rewind(seqs[2], false, None).unwrap_err().code(),
        ErrorCode::BadRequest
    );

    // Rewinding to the very first prompt starts the agent's session over.
    thread
        .rewind(seqs[0], false, Some("again".to_owned()))
        .unwrap();
    fixture.wait(info.id, |records| finished(records) == 5);
    let starts = agent_starts(&args);
    assert!(!starts.last().unwrap().contains("--resume"), "{starts:?}");

    // Deleting the thread deletes the copies it made of the folder.
    assert!(!fixture.git(&["for-each-ref", "refs/atur"]).is_empty());
    fixture.registry.discard(info.id).unwrap();
    assert_eq!(fixture.git(&["for-each-ref", "refs/atur"]), "");
}

#[test]
fn a_folder_without_git_rewinds_the_conversation_but_not_the_files() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    thread.prompt("two").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let seqs = prompt_seqs(&records);
    let checkpoint = checkpoint_of(&records, seqs[1]).unwrap();
    assert!(!checkpoint.files && checkpoint.rewind);

    let refused = thread.rewind(seqs[1], true, None).unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    assert!(refused.message().contains("weren't saved"));
    // Nothing happened: no record, and the same prompt can still be
    // rewound to without files.
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::Rewound(_)))
    );
    thread.rewind(seqs[1], false, None).unwrap();
}

#[test]
fn a_fork_continues_a_copy_of_the_conversation_and_leaves_the_original_alone() {
    let fixture = Fixture::memory();
    let args = fixture.fake_claude_turns();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    thread.prompt("two").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let seqs = prompt_seqs(&records);
    // Any record of the first turn names it: here its prompt.
    let fork = fixture
        .registry
        .fork_thread(info.id, seqs[0], None)
        .unwrap();
    assert_ne!(fork.id, info.id);
    assert_eq!(fork.project, info.project);
    assert_eq!(fork.directory, info.directory);

    let copy = fixture.registry.thread(fork.id).unwrap();
    let copied = copy.history(u64::MAX, 512).unwrap().records;
    // Turn one's records, a checkpoint for it, and nothing of turn two.
    let texts: Vec<&str> = copied
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(prompt.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["one"]);
    assert_eq!(finished(&copied), 1);
    assert_eq!(
        checkpoint_of(&copied, prompt_seqs(&copied)[0]),
        Some(muxy_protocol::CheckpointEvent {
            prompt: prompt_seqs(&copied)[0],
            // The copies of the folder belong to the original.
            files: false,
            rewind: true,
            fork: true,
        })
    );
    // Its agent starts with its first prompt, as a session of its own cut
    // after turn one's reply.
    assert_eq!(agent_starts(&args).len(), 1);
    copy.prompt("continue here").unwrap();
    let copied = fixture.wait(fork.id, |records| finished(records) == 2);
    let starts = agent_starts(&args);
    assert!(
        starts
            .last()
            .unwrap()
            .ends_with("--resume abc-session --resume-session-at uuid-1 --fork-session"),
        "{starts:?}"
    );
    assert_eq!(copy.info().agent_session.as_deref(), Some("forked-session"));
    assert!(copy.info().title.starts_with("Fork of "));
    // The original has what it had, and its session is untouched.
    let original = fixture.wait(info.id, |records| finished(records) == 2);
    assert_eq!(prompt_seqs(&original), seqs);
    assert_eq!(thread.info().agent_session.as_deref(), Some("abc-session"));
    // Both can be rewound to the inherited turn.
    assert!(
        checkpoint_of(&copied, prompt_seqs(&copied)[0])
            .unwrap()
            .rewind
    );
}

#[test]
fn agents_that_cannot_continue_from_a_message_offer_neither_action() {
    let fixture = Fixture::memory();
    let info = fixture.start(Some("hello"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::Checkpoint(_)))
    );
    let seq = prompt_seqs(&records)[0];
    assert_eq!(
        thread.rewind(seq, false, None).unwrap_err().code(),
        ErrorCode::Unsupported
    );
    assert_eq!(
        fixture
            .registry
            .fork_thread(info.id, seq, None)
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    let options = fixture.registry.agent_options();
    let option = |provider| options.iter().find(|o| o.provider == provider).unwrap();
    let history = |provider| option(provider).history;
    for provider in [
        AgentProvider::Claude,
        AgentProvider::Codex,
        AgentProvider::Zai,
    ] {
        assert!(history(provider).rewind && history(provider).fork);
    }
    assert_eq!(
        history(AgentProvider::Antigravity),
        muxy_protocol::AgentHistory::default()
    );
}

#[test]
fn a_conversation_a_terminal_had_cannot_be_rewound_to_after_it() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    // A terminal takes the conversation and gives it back: the session may
    // hold turns the thread's records don't.
    thread
        .hand_off(SessionId::from(std::num::NonZeroU64::new(7).unwrap()))
        .unwrap();
    thread.take_back().unwrap();
    thread.prompt("two").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let seqs = prompt_seqs(&records);
    // Turn two began after the gap, so it can't be gone back to; turn one,
    // before it, still can be forked from.
    assert!(!checkpoint_of(&records, seqs[1]).unwrap().rewind);
    assert!(checkpoint_of(&records, seqs[0]).unwrap().fork);
    assert_eq!(
        thread.rewind(seqs[1], false, None).unwrap_err().code(),
        ErrorCode::BadRequest
    );
}

#[test]
fn nothing_is_rewound_or_forked_while_the_agent_works() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let first = prompt_seqs(&records)[0];
    thread.prompt("hang").unwrap();
    fixture.wait(info.id, |records| {
        records
            .iter()
            .any(|record| matches!(&record.event, ThreadEvent::Prompt(p) if p.text == "hang"))
    });
    let refused = thread.rewind(first, false, None).unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    assert!(
        refused.message().contains("working"),
        "{}",
        refused.message()
    );
    let refused = fixture
        .registry
        .fork_thread(info.id, first, None)
        .unwrap_err();
    assert!(
        refused.message().contains("working"),
        "{}",
        refused.message()
    );
    // Nothing was recorded or started by the refusals.
    let records = thread.history(u64::MAX, 512).unwrap().records;
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::Rewound(_)))
    );
    // Stopping the turn makes the thread free again.
    thread.interrupt().unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
    thread.rewind(first, false, None).unwrap();
}

#[test]
fn files_are_not_restored_while_another_thread_works_in_the_folder() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    fixture.checkout();
    let a = fixture.root.join("a.txt");
    fs::write(&a, "start\n").unwrap();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let first = prompt_seqs(&records)[0];
    fs::write(&a, "after one\n").unwrap();
    // A fork shares the folder; its agent is busy.
    let fork = fixture.registry.fork_thread(info.id, first, None).unwrap();
    let copy = fixture.registry.thread(fork.id).unwrap();
    copy.prompt("hang").unwrap();
    fixture.wait(fork.id, |records| {
        records
            .iter()
            .any(|record| matches!(&record.event, ThreadEvent::Prompt(p) if p.text == "hang"))
    });
    let refused = thread.rewind(first, true, None).unwrap_err();
    assert_eq!(refused.code(), ErrorCode::BadRequest);
    assert!(
        refused.message().contains("Another thread is working"),
        "{}",
        refused.message()
    );
    assert_eq!(fs::read_to_string(&a).unwrap(), "after one\n");
    assert!(
        !thread
            .history(u64::MAX, 512)
            .unwrap()
            .records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::Rewound(_)))
    );
    // Once the fork is stopped, the files can be restored too.
    copy.interrupt().unwrap();
    fixture.wait(fork.id, |records| finished(records) == 2);
    thread.rewind(first, true, None).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "start\n");
}

/// The prompt a rewind goes back to is hidden with what followed it: a
/// fork takes none of it.
#[test]
fn a_fork_after_a_rewind_leaves_out_the_prompt_it_went_back_to() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    thread.prompt("two").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let seqs = prompt_seqs(&records);
    thread
        .rewind(seqs[1], false, Some("two, edited".to_owned()))
        .unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 3);
    let edited = *prompt_seqs(&records).last().unwrap();
    let fork = fixture.registry.fork_thread(info.id, edited, None).unwrap();
    let copied = fixture
        .registry
        .thread(fork.id)
        .unwrap()
        .history(u64::MAX, 512)
        .unwrap()
        .records;
    let texts: Vec<&str> = copied
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(prompt.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["one", "two, edited"]);
}

#[test]
fn the_files_a_restore_saved_can_be_put_back() {
    let fixture = Fixture::memory();
    fixture.fake_claude_turns();
    fixture.checkout();
    let a = fixture.root.join("a.txt");
    fs::write(&a, "start\n").unwrap();
    let info = fixture.start_with(AgentProvider::Claude, Some("one"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let first = prompt_seqs(&records)[0];
    fs::write(&a, "after one\n").unwrap();
    thread.rewind(first, true, None).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "start\n");
    let saved = thread
        .history(u64::MAX, 512)
        .unwrap()
        .records
        .iter()
        .find_map(|record| match &record.event {
            ThreadEvent::Rewound(rewound) => rewound.saved.clone(),
            _ => None,
        })
        .unwrap();

    // Another thread's copies, or a branch, are not this thread's to put back.
    for refused in ["refs/heads/main", "refs/atur/threads/ffff/0"] {
        assert_eq!(
            thread.restore_saved(refused).unwrap_err().code(),
            ErrorCode::BadRequest
        );
    }
    thread.restore_saved(&saved).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "after one\n");
    // The conversation stays as it was, with a record of what was done, and
    // the files from just before are kept too.
    let records = thread.history(u64::MAX, 512).unwrap().records;
    let warning = records
        .iter()
        .rev()
        .find_map(|record| match &record.event {
            ThreadEvent::Warning(text) => Some(text.text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(warning.contains("before-undo-"), "{warning}");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, ThreadEvent::Rewound(_)))
            .count(),
        1
    );
}

/// Claude Code with background work: a prompt containing "bg" starts a task
/// that ends once `$GO_FILE` exists, and the CLI then takes a turn of its
/// own; one containing "sub" starts a subagent that asks before a command and
/// ends when it is answered. "srv" starts a command in a process group of its
/// own, as Claude Code does, whose PID goes to `$GO_FILE`; "two" two tasks
/// that end at once and get a turn each; "die" crashes. Settings it is sent
/// are noted in `$ARGS_FILE`.
const CLAUDE_BACKGROUND: &str = r#"
echo "$0 $*" >> "$ARGS_FILE"
srv=
bye() { [ -z "$srv" ] || kill -9 "$srv"; exit 143; }
trap bye TERM
task() { printf '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"%s","description":"Run the suite"}]}\n' "$1"; }
turn() { printf '{"type":"assistant","uuid":"uuid-%s","message":{"id":"m%s","role":"assistant","content":[{"type":"text","text":"%s"}]},"parent_tool_use_id":null}\n' "$1" "$1" "$1"; }
none() { echo '{"type":"system","subtype":"background_tasks_changed","tasks":[]}'; }
own() {
  echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
  echo '{"type":"system","subtype":"status","status":"requesting"}'
  turn own
  echo '{"type":"result","subtype":"success","origin":{"kind":"task-notification"},"usage":{}}'
}
while read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"subtype":"set_model"'*) echo "live set_model $line" >> "$ARGS_FILE" ;;
    *'"subtype":"set_permission_mode"'*) echo "live $line" >> "$ARGS_FILE" ;;
    *'"behavior":"allow"'*) echo '{"type":"system","subtype":"background_tasks_changed","tasks":[]}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
      case "$line" in
        *bg*) task local_bash; turn bg
          ( while [ ! -e "$GO_FILE" ]; do sleep 0.05; done; none; own ) & ;;
        *two*) task local_bash; turn two
          ( while [ ! -e "$GO_FILE" ]; do sleep 0.05; done; none; own; sleep 0.5; own ) & ;;
        *srv*) task local_bash; turn srv
          set -m; sleep 300 & srv=$!; set +m; echo $srv > "$GO_FILE" ;;
        *hang*) turn hang; continue ;;
        *die*) exit 1 ;;
        *sub*) task local_agent
          echo '{"type":"control_request","request_id":"p1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"agent_id":"b1"}}'
          turn sub ;;
        *) turn plain ;;
      esac
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
bye
"#;

impl Fixture {
    /// Claude Code with background work ([`CLAUDE_BACKGROUND`]); returns the
    /// file its command lines are noted in, and the one that ends its task.
    fn fake_claude_background(&self) -> (PathBuf, PathBuf) {
        let aux = temp_root();
        let (args, go) = (aux.join("args"), aux.join("go"));
        let mut spec = AgentSpec::claude(std::env::temp_dir());
        "sh".clone_into(&mut spec.program);
        spec.args = vec!["-c".to_owned(), CLAUDE_BACKGROUND.to_owned()];
        spec.env = vec![
            ("ARGS_FILE".to_owned(), args.display().to_string()),
            ("GO_FILE".to_owned(), go.display().to_string()),
        ];
        *self
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec);
        (args, go)
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn warned(records: &[ThreadRecord], text: &str) -> bool {
    records
        .iter()
        .any(|record| matches!(&record.event, ThreadEvent::Warning(w) if w.text.contains(text)))
}

/// Stopping the agent would kill its background work: new settings wait for
/// it, and for the turn the agent takes when it ends.
#[test]
fn background_work_outlives_a_settings_change_and_its_end_is_a_turn() {
    let fixture = Fixture::memory();
    let (args, go) = fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("bg"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    let shown = thread.info();
    assert_eq!((shown.state, shown.background.count), (AgentState::Done, 1));
    assert_eq!(shown.background.tasks[0].title, "Run the suite");
    let listed = || fixture.registry.list_threads()[0].background;
    assert_eq!(listed(), 1);

    let settings = muxy_protocol::ThreadSettings {
        model: Some("claude-sonnet-5-5".to_owned()),
        ..muxy_protocol::ThreadSettings::default()
    };
    thread.configure(settings).unwrap();
    // Stopping between turns stops nothing either.
    thread.interrupt().unwrap();
    until("the running agent gets the settings", || {
        agent_starts(&args)
            .iter()
            .any(|line| line.contains("live set_model"))
    });
    assert!(thread.has_agent());
    assert_eq!(thread.info().background.count, 1);

    fs::write(&go, "").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    let kinds: Vec<&str> = kinds(&records)
        .into_iter()
        .filter(|kind| ["started", "finished"].contains(kind))
        .collect();
    assert_eq!(kinds, ["started", "finished", "started", "finished"]);
    until("the agent restarts for the settings after its turn", || {
        !thread.has_agent()
    });
    assert_eq!((thread.info().background.count, listed()), (0, 0));

    // The agent's own turn belongs to the prompt before it: the next prompt
    // begins after it, and a fork of that prompt has both turns.
    thread.prompt("plain").unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 3);
    let seqs = prompt_seqs(&records);
    let fork = fixture
        .registry
        .fork_thread(info.id, seqs[0], None)
        .unwrap();
    let copied = fixture.registry.thread(fork.id).unwrap();
    assert_eq!(finished(&copied.history(u64::MAX, 512).unwrap().records), 2);
    thread
        .rewind(seqs[1], false, Some("plain again".to_owned()))
        .unwrap();
    fixture.wait(info.id, |records| finished(records) == 4);
    let starts = agent_starts(&args);
    assert!(
        starts
            .last()
            .unwrap()
            .ends_with("--resume abc-session --resume-session-at uuid-own"),
        "{starts:?}"
    );
}

/// A background subagent asks when no turn runs: the thread waits for the
/// answer, and is done, not working, after it.
#[test]
fn a_background_subagent_asks_after_the_turn_ended() {
    let fixture = Fixture::memory();
    fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("sub"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    let shown = thread.info();
    assert_eq!((shown.state, shown.pending.len()), (AgentState::Blocked, 1));
    thread.prompt("plain").unwrap();
    assert_eq!(thread.info().queue.prompts.len(), 1);
    thread.answer("p1", AgentDecision::Allow).unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
    until("the thread is done", || {
        let shown = thread.info();
        shown.state == AgentState::Done && shown.background.count == 0
    });
}

/// Whatever ends the agent with work in the background says so, also a
/// server that died, and leaves no approval waiting.
#[test]
fn background_work_that_ended_with_the_agent_is_told() {
    let fixture = Fixture::memory();
    fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("sub"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    // The folder as a server that died now would leave it.
    let died = temp_root();
    copy_folder(&fixture.registry.threads.folder(info.id), &died);
    let lost = super::live::Thread::load(died, fixture.registry.threads.context()).unwrap();
    let records = lost.history(u64::MAX, 512).unwrap().records;
    assert!(warned(&records, "may still be running"));
    assert_eq!(lost.info().background.count, 0);
    let count = |kind: &str| kinds(&records).iter().filter(|k| **k == kind).count();
    assert_eq!((count("asked"), count("answered")), (1, 1));

    let first = prompt_seqs(&records)[0];
    until("the approval is answered or withdrawn", || {
        thread.answer("p1", AgentDecision::Allow).is_ok()
    });
    until("the subagent ended", || thread.info().background.count == 0);
    thread.prompt("bg").unwrap();
    fixture.wait(info.id, |records| finished(records) == 2);
    thread.rewind(first, false, None).unwrap();
    assert_eq!(thread.info().background.count, 0);
    let records = thread.history(u64::MAX, 512).unwrap().records;
    assert!(warned(&records, "1 background task ended"));
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A server that stops waits for its agents, which end what they run in
/// process groups of its own; nothing may meet the next server.
#[test]
fn a_stopping_server_leaves_no_agent_and_no_background_command() {
    let fixture = Fixture::memory();
    let (_, pid) = fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("srv"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    until("the command runs", || {
        fs::read_to_string(&pid).is_ok_and(|pid| alive(pid.trim()))
    });
    let pid = fs::read_to_string(&pid).unwrap();
    fixture.registry.shutdown();
    assert!(!alive(pid.trim()));
    let records = thread.history(u64::MAX, 512).unwrap().records;
    assert!(warned(&records, "1 background task ended with the agent"));
    // A client still connected starts none meanwhile.
    assert!(thread.prompt("plain").is_err());
}

/// Going back ends the command before the files are restored.
#[test]
fn background_commands_end_before_files_are_restored() {
    let fixture = Fixture::memory();
    let (_, pid) = fixture.fake_claude_background();
    fixture.checkout();
    fs::write(fixture.root.join("a.txt"), "start").unwrap();
    let info = fixture.start_with(AgentProvider::Claude, Some("srv"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    fs::write(fixture.root.join("a.txt"), "after").unwrap();
    let first = prompt_seqs(&records)[0];
    thread.rewind(first, true, None).unwrap();
    assert!(!alive(fs::read_to_string(&pid).unwrap().trim()));
    assert_eq!(
        fs::read_to_string(fixture.root.join("a.txt")).unwrap(),
        "start"
    );
    let records = thread.history(u64::MAX, 512).unwrap().records;
    assert!(warned(&records, "1 background task ended with the agent"));
}

/// An agent that dies by itself doesn't end its tasks, and says nothing.
#[test]
fn a_crash_with_background_work_is_told() {
    let fixture = Fixture::memory();
    fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("bg"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    thread.prompt("die").unwrap();
    let records = fixture.wait(info.id, |records| kinds(records).contains(&"exited"));
    assert!(warned(&records, "may still be running"));
    assert_eq!(thread.info().background.count, 0);
}

/// The list says what runs now, not what a server that died left in
/// `meta.json`.
#[test]
fn a_dead_servers_background_work_is_not_listed() {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_claude_background();
        let info = fixture.start_with(AgentProvider::Claude, Some("plain"));
        fixture.wait(info.id, |records| finished(records) == 1);
        fixture.keep = true;
        info
    };
    let fixture = Fixture::persistent(root);
    let meta = fixture.registry.threads.folder(info.id).join("meta.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    saved["background"] = 2.into();
    fs::write(&meta, serde_json::to_vec(&saved).unwrap()).unwrap();
    let listed = fixture.registry.list_threads();
    let listed = listed.iter().find(|t| t.session == info.id).unwrap();
    assert_eq!(listed.background, 0);
}

/// Less access reaches the agent at once: in a turn, and while only a
/// background subagent waits for an approval. More waits for the turn's end.
#[test]
fn a_lowered_access_does_not_wait_for_the_turn() {
    let fixture = Fixture::memory();
    let (args, _) = fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("sub"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    assert_eq!(thread.info().state, AgentState::Blocked);
    let configure = |access| {
        let settings = muxy_protocol::ThreadSettings {
            access,
            ..thread.info().settings.unwrap()
        };
        thread.configure(settings).unwrap();
    };
    // The stand-in's mode is always the same one; that it is told counts.
    let told = || {
        agent_starts(&args)
            .iter()
            .filter(|line| line.contains("set_permission_mode"))
            .count()
    };
    assert_eq!(told(), 0);
    configure(AgentAccess::AcceptEdits);
    until("the waiting agent takes it", || told() == 1);
    thread.answer("p1", AgentDecision::Allow).unwrap();
    until("the subagent ended", || thread.info().background.count == 0);

    let info = fixture.start_with(AgentProvider::Claude, Some("hang"));
    let thread = fixture.registry.thread(info.id).unwrap();
    until("the turn runs", || {
        thread.info().state == AgentState::Working
    });
    let configure = |access| {
        let settings = muxy_protocol::ThreadSettings {
            access,
            ..thread.info().settings.unwrap()
        };
        thread.configure(settings).unwrap();
    };
    configure(AgentAccess::AcceptEdits);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(told(), 1, "a higher one waits");
    configure(AgentAccess::Ask);
    until("the lower one arrives", || told() == 2);
    assert_eq!(thread.info().state, AgentState::Working);
}

/// Files are not put back under the thread's own background subagent.
#[test]
fn saved_files_are_not_put_back_while_a_subagent_works() {
    let fixture = Fixture::memory();
    fixture.fake_claude_background();
    fixture.checkout();
    fs::write(fixture.root.join("a.txt"), "start").unwrap();
    let info = fixture.start_with(AgentProvider::Claude, Some("sub"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    let saved = format!("refs/atur/threads/{:x}/before-revert-0-1", info.id.get());
    let refused = thread.restore_saved(&saved).unwrap_err();
    assert!(
        refused.message().contains("subagent"),
        "{}",
        refused.message()
    );
}

/// Each result gets a turn of its own: settings that wait must not stop the
/// agent between the two.
#[test]
fn settings_wait_for_every_result() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_claude_background();
    let info = fixture.start_with(AgentProvider::Claude, Some("two"));
    let thread = fixture.registry.thread(info.id).unwrap();
    fixture.wait(info.id, |records| finished(records) == 1);
    let settings = muxy_protocol::ThreadSettings {
        effort: Some("high".to_owned()),
        ..thread.info().settings.unwrap()
    };
    thread.configure(settings).unwrap();
    fs::write(&go, "").unwrap();
    fixture.wait(info.id, |records| finished(records) == 3);
    until("the agent restarts then", || !thread.has_agent());
}

/// Handing over waits for the background work without the thread's lock: the
/// thread is listed and read meanwhile, and a prompt that comes then runs in
/// the thread when the hand-off fails, never beside the old agent.
#[test]
fn a_thread_stays_usable_while_its_agent_is_stopped() {
    let fixture = Fixture::memory();
    let (args, _) = fixture.fake_claude_background();
    // An agent that ignores the request, so it is killed after its time.
    {
        let agents = &fixture.registry.threads.agents;
        let mut fake = agents.fake.lock().unwrap();
        let script = &mut fake.as_mut().unwrap().args[1];
        *script = script
            .replace("trap bye TERM", "trap '' TERM")
            .replace("done\nbye\n", "done\nwhile :; do sleep 0.1; done\n");
    }
    let info = fixture.start_with(AgentProvider::Claude, Some("bg"));
    let thread = fixture.registry.thread(info.id).unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 1);
    let first = prompt_seqs(&records)[0];
    let going_back = {
        let thread = Arc::clone(&thread);
        std::thread::spawn(move || thread.rewind(first, false, None))
    };
    until("the agent is asked to stop", || !thread.has_agent());
    let asked = Instant::now();
    assert_eq!(fixture.registry.list_threads().len(), 1);
    assert!(thread.handing().is_err());
    thread.prompt("plain").unwrap();
    assert_eq!(thread.info().queue.prompts.len(), 1);
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "the lock was held"
    );
    let starts = || {
        let lines = agent_starts(&args);
        lines
            .iter()
            .filter(|line| line.contains("--input-format"))
            .count()
    };
    assert_eq!(starts(), 1, "no agent beside the one that ends");
    going_back.join().unwrap().unwrap();
    let records = fixture.wait(info.id, |records| finished(records) == 2);
    assert!(warned(&records, "may still be running"));
    assert_eq!(starts(), 2);
    assert_eq!(thread.info().queue.prompts.len(), 0);
}

/// Leaves in `folder` the note of a server that was killed, and the agent it
/// names, which ignores SIGTERM and runs a command in a group of its own.
fn leave_an_orphan(folder: &std::path::Path) -> (std::process::Child, String) {
    use std::os::unix::process::CommandExt;
    let file = temp_root().join("pid");
    let script = format!(
        "trap '' TERM; set -m; sleep 300 & echo $! > {}; while :; do sleep 0.1; done",
        file.display()
    );
    let agent = std::process::Command::new("sh")
        .args(["-c", &script])
        .process_group(0)
        .spawn()
        .unwrap();
    until("its command runs", || {
        fs::read_to_string(&file).is_ok_and(|pid| alive(pid.trim()))
    });
    let mut server = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let named = |pid| super::orphan::ProcessId::of(pid).unwrap();
    let note = serde_json::json!({ "agent": named(agent.id()), "server": named(server.id()) });
    server.kill().unwrap();
    server.wait().unwrap();
    fs::write(folder.join("process.json"), note.to_string()).unwrap();
    let command = fs::read_to_string(&file).unwrap().trim().to_owned();
    (agent, command)
}

/// A saved thread, and a server after its own that hasn't loaded it.
fn unopened_thread() -> (Fixture, SessionInfo) {
    let root = temp_root();
    let info = {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_claude_background();
        let info = fixture.start_with(AgentProvider::Claude, Some("plain"));
        fixture.wait(info.id, |records| finished(records) == 1);
        let note = fixture
            .registry
            .threads
            .folder(info.id)
            .join("process.json");
        assert!(note.exists());
        fixture.registry.shutdown();
        assert!(!note.exists(), "the agent ended normally");
        fixture.keep = true;
        info
    };
    (Fixture::persistent(root), info)
}

#[test]
fn a_started_server_ends_the_agents_of_threads_nobody_opens() {
    let (fixture, info) = unopened_thread();
    let folder = fixture.registry.threads.folder(info.id);
    let (mut agent, command) = leave_an_orphan(&folder);
    fixture.registry.end_orphaned_agents();
    until("the agent and its command ended", || {
        !matches!(agent.try_wait(), Ok(None)) && !alive(&command)
    });
    until("the note is gone", || !folder.join("process.json").exists());
}

#[test]
fn deleting_a_thread_nobody_opened_ends_its_old_agent() {
    let (fixture, info) = unopened_thread();
    let folder = fixture.registry.threads.folder(info.id);
    let (mut agent, command) = leave_an_orphan(&folder);
    let asked = Instant::now();
    fixture.registry.threads.discard(info.id);
    // It takes 3 seconds to be killed, which nobody waits for.
    assert!(asked.elapsed() < Duration::from_secs(2));
    assert!(!folder.exists());
    until("the agent and its command ended", || {
        !matches!(agent.try_wait(), Ok(None)) && !alive(&command)
    });
}
