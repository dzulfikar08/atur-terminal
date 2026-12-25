//! Threads that start threads, with a stand-in for Claude Code.

use std::path::{Path, PathBuf};

use muxy_protocol::{
    HeldReason, MAX_TURNS_FROM_REPORTS, MAX_TURNS_FROM_THREADS, MAX_WORKING_BELOW, PromptEvent,
    PromptOrigin, StartFromThread, ThreadCall, ThreadOutcome, ThreadSettings, ThreadStatus,
    WorktreeAction,
};

use super::*;

/// Notes every message it gets in `$SEEN_FILE`. A prompt with `HOLD-IT`
/// waits for `$GO_FILE` before it answers, `BG-IT` leaves a background
/// command that ends then, `SUB-IT` a background subagent, `ASK-IT` asks the user first, `FAIL-IT` fails.
const CLAUDE: &str = r#"
say() { printf '{"type":"assistant","uuid":"uuid-%s","message":{"id":"m%s","role":"assistant","content":[{"type":"text","text":"%s"}]},"parent_tool_use_id":null}\n' "$1" "$1" "$1"; }
go() { while [ ! -e "$GO_FILE" ]; do sleep 0.05; done; }
echo "args $*" >> "$SEEN_FILE"
while read -r line; do
  printf '%s\n' "$line" >> "$SEEN_FILE"
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
      say working
      case "$line" in
        *FAIL-IT*) echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["no credit"],"usage":{}}'; continue ;;
        *HOLD-IT*) go; say held ;;
        *ASK-IT*)
          echo '{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"t1","input":{"questions":[{"question":"Which database?","header":"Database","multiSelect":false,"options":[{"label":"SQLite","description":"One file"},{"label":"Postgres","description":"A server"}]}]}}}'
          read -r reply; say asked ;;
        *BG-IT*|*SUB-IT*)
          case "$line" in *SUB-IT*) kind=local_agent ;; *) kind=local_bash ;; esac
          printf '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"%s","description":"Run the suite"}]}\n' "$kind"
          say started
          ( go
            echo '{"type":"system","subtype":"background_tasks_changed","tasks":[]}'
            echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
            echo '{"type":"system","subtype":"status","status":"requesting"}'
            say suite-passed
            echo '{"type":"result","subtype":"success","origin":{"kind":"task-notification"},"usage":{}}' ) & ;;
        *) say plain ;;
      esac
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
"#;

impl Fixture {
    /// Runs [`CLAUDE`]; returns the file of what it was sent and the one it
    /// waits for.
    fn fake_family(&self) -> (PathBuf, PathBuf) {
        let aux = self.root.join("aux");
        fs::create_dir_all(&aux).unwrap();
        let (seen, go) = (aux.join("seen"), aux.join("go"));
        let mut spec = AgentSpec::claude(std::env::temp_dir());
        "sh".clone_into(&mut spec.program);
        spec.args = vec!["-c".to_owned(), CLAUDE.to_owned(), "claude".to_owned()];
        spec.env = vec![
            ("SEEN_FILE".to_owned(), seen.display().to_string()),
            ("GO_FILE".to_owned(), go.display().to_string()),
        ];
        *self
            .registry
            .threads
            .agents
            .fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec);
        (seen, go)
    }

    fn parent(&self, prompt: Option<&str>, access: AgentAccess) -> SessionId {
        let info = self.start_with(AgentProvider::Claude, None);
        let thread = self.registry.thread(info.id).unwrap();
        thread
            .configure(ThreadSettings {
                access,
                ..ThreadSettings::default()
            })
            .unwrap();
        // New settings stopped it, and only a running agent has calls.
        thread.ensure_agent().unwrap();
        if let Some(prompt) = prompt {
            thread.prompt(prompt).unwrap();
        }
        info.id
    }

    fn call(&self, by: SessionId, call: ThreadCall) -> Result<AgentReply, crate::ServerError> {
        self.registry.as_thread(by, call)
    }

    fn start_child(&self, by: SessionId, prompt: &str) -> Result<SessionId, crate::ServerError> {
        self.start_as(by, prompt, "Child", true)
    }

    fn start_as(
        &self,
        by: SessionId,
        prompt: &str,
        title: &str,
        child: bool,
    ) -> Result<SessionId, crate::ServerError> {
        start_from(&self.registry, by, prompt, title, child)
    }

    fn send(&self, by: SessionId, to: SessionId, text: &str, steer: bool) {
        let send = ThreadCall::Send {
            to,
            text: text.to_owned(),
            steer,
        };
        self.call(by, send).unwrap();
    }

    fn status(&self, by: SessionId, of: SessionId, take: bool) -> ThreadStatus {
        let call = ThreadCall::Status {
            threads: vec![of],
            take,
        };
        match self.call(by, call).unwrap() {
            AgentReply::Statuses(mut statuses) => statuses.remove(0),
            other => panic!("{other:?}"),
        }
    }
}

fn start_from(
    registry: &Registry,
    by: SessionId,
    prompt: &str,
    title: &str,
    child: bool,
) -> Result<SessionId, crate::ServerError> {
    let start = StartFromThread {
        project: None,
        operation: OperationId::new(),
        prompt: prompt.to_owned(),
        title: Some(title.to_owned()),
        model: None,
        effort: None,
        worktree: None,
        child,
    };
    match registry.as_thread(by, ThreadCall::Start(Box::new(start)))? {
        AgentReply::Started(info) => Ok(info.id),
        other => panic!("{other:?}"),
    }
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reports(records: &[ThreadRecord]) -> Vec<&PromptEvent> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(prompt),
            _ => None,
        })
        .filter(|prompt| {
            prompt
                .from
                .as_ref()
                .is_some_and(|from| from.origin == PromptOrigin::Report)
        })
        .collect()
}

fn records(fixture: &Fixture, id: SessionId) -> Vec<ThreadRecord> {
    let thread = fixture.registry.thread(id).unwrap();
    thread.history(u64::MAX, 512).unwrap().records
}

#[test]
fn a_child_reports_once_to_a_parent_that_waits_for_nothing() {
    let fixture = Fixture::memory();
    let (seen, _) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "do it").unwrap();
    let all = fixture.wait(parent, |records| {
        reports(records).len() == 1 && finished(records) == 1
    });
    let report = reports(&all)[0];
    assert!(report.text.contains("\"Child\" ("), "{}", report.text);
    assert!(report.text.contains("finished."), "{}", report.text);
    assert!(report.text.contains("plain"), "{}", report.text);
    assert!(
        all.iter().any(
            |record| matches!(&record.event, ThreadEvent::Delegated(to) if to.session == child)
        )
    );
    // The child is told who asks, and the parent that no user speaks.
    let seen = fs::read_to_string(seen).unwrap();
    assert!(seen.contains("[Task from the agent of the thread "));
    assert!(seen.contains("[Report on \\\"Child\\\" ("));

    // It has the parent's access, and its title stays.
    let info = fixture.registry.thread(child).unwrap().info();
    assert_eq!(info.settings.unwrap().access, AgentAccess::Full);
    assert_eq!(info.title, "Child");
    let listed = fixture.registry.list_threads();
    let entry = listed.iter().find(|entry| entry.session == child).unwrap();
    assert_eq!(entry.parent, Some(parent));

    // The user going on with the child is not the parent's business.
    let thread = fixture.registry.thread(child).unwrap();
    thread.prompt("and this").unwrap();
    fixture.wait(child, |records| finished(records) == 2);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(reports(&records(&fixture, parent)).len(), 1);
}

#[test]
fn a_report_a_wait_took_is_not_sent_again() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(Some("HOLD-IT"), AgentAccess::Full);
    let child = fixture.start_child(parent, "FAIL-IT").unwrap();
    eventually("the child failed", || {
        fixture.status(parent, child, false).settled
    });
    // Busy, the parent gets no prompt; looking takes nothing.
    assert!(reports(&records(&fixture, parent)).is_empty());
    let status = fixture.status(parent, child, true);
    assert_eq!(status.reports.len(), 1);
    assert_eq!(status.reports[0].outcome, ThreadOutcome::Failed);
    assert_eq!(status.reports[0].reply, "working");
    assert!(!status.reports[0].detail.is_empty());
    fs::write(&go, "").unwrap();
    fixture.wait(parent, |records| finished(records) == 1);
    std::thread::sleep(Duration::from_millis(300));
    let all = records(&fixture, parent);
    assert!(reports(&all).is_empty());
    // The turn that waited completed, so it is crossed off.
    let index = &fixture.registry.threads.index;
    assert!(!index.took(parent) && !index.owes(parent));

    // With the parent idle, no wait can be running: the report goes to it.
    fixture
        .call(
            parent,
            ThreadCall::Send {
                to: child,
                text: "again".to_owned(),
                steer: false,
            },
        )
        .unwrap();
    fixture.wait(parent, |records| reports(records).len() == 1);
}

#[test]
fn a_child_is_not_finished_while_its_background_work_runs() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "BG-IT").unwrap();
    fixture.wait(child, |records| finished(records) == 1);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!fixture.status(parent, child, false).settled);
    assert!(reports(&records(&fixture, parent)).is_empty());
    fs::write(&go, "").unwrap();
    let all = fixture.wait(parent, |records| reports(records).len() == 1);
    assert!(reports(&all)[0].text.contains("suite-passed"));
}

#[test]
fn a_child_that_asks_is_reported_and_then_reports_its_end() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "ASK-IT").unwrap();
    let all = fixture.wait(parent, |records| {
        reports(records).len() == 1 && finished(records) == 1
    });
    let text = &reports(&all)[0].text;
    assert!(
        text.contains("waits for the user's answer: Which database?"),
        "{text}"
    );
    let thread = fixture.registry.thread(child).unwrap();
    let question = thread.info().pending_questions[0].id.clone();
    thread.answer_question(&question, None).unwrap();
    let all = fixture.wait(parent, |records| reports(records).len() == 2);
    assert!(reports(&all)[1].text.contains("asked"));
}

#[test]
fn reports_survive_the_server_and_come_once() {
    let root = temp_root();
    let (parent, child) = {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_family();
        let parent = fixture.parent(Some("HOLD-IT"), AgentAccess::Full);
        let child = fixture.start_child(parent, "HOLD-IT").unwrap();
        fixture.wait(child, |records| kinds(records).contains(&"started"));
        fixture.keep = true;
        (parent, child)
    };
    // Nothing is sent while the server stops, or before the next one asks.
    let meta = |id: SessionId| {
        root.join("sessions/threads")
            .join(format!("{:016x}", id.get()))
            .join("meta.json")
    };
    let owed = fs::read(meta(child)).unwrap();
    {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_family();
        assert!(reports(&records(&fixture, parent)).is_empty());
        fixture.registry.resume_delegated_threads();
        let all = fixture.wait(parent, |records| reports(records).len() == 1);
        let text = &reports(&all)[0].text;
        assert!(text.contains("the server restarted"), "{text}");
        fixture.wait(parent, |records| finished(records) == 2);
        fixture.keep = true;
    }
    // As if the server had died before it crossed the report off.
    let saved: super::super::Meta = serde_json::from_slice(&owed).unwrap();
    assert_eq!(saved.maker.unwrap().task.unwrap().due.len(), 1);
    fs::write(meta(child), owed).unwrap();
    let fixture = Fixture::persistent(root);
    fixture.fake_family();
    fixture.registry.resume_delegated_threads();
    eventually("the report is crossed off", || {
        !fixture.registry.threads.index.owes(parent)
    });
    assert_eq!(reports(&records(&fixture, parent)).len(), 1);
}

#[test]
fn a_thread_passes_on_no_more_access_than_it_has() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let low = fixture.parent(None, AgentAccess::Ask);
    let high = fixture.parent(None, AgentAccess::Full);
    let send = |from: SessionId, to: SessionId| {
        fixture.call(
            from,
            ThreadCall::Send {
                to,
                text: "run this".to_owned(),
                steer: true,
            },
        )
    };
    let error = send(low, high).unwrap_err();
    assert!(error.message().contains("more access"), "{error}");
    assert!(send(high, low).is_ok());
    assert!(send(low, low).is_err());

    let child = fixture.start_child(low, "HOLD-IT").unwrap();
    let settings = |id| {
        let info = fixture.registry.thread(id).unwrap().info();
        info.settings.unwrap()
    };
    assert_eq!(settings(child).access, AgentAccess::Ask);
    // Raised by the user since: the parent can't steer it any more.
    fixture
        .registry
        .thread(child)
        .unwrap()
        .configure(ThreadSettings {
            access: AgentAccess::AcceptEdits,
            ..ThreadSettings::default()
        })
        .unwrap();
    assert!(send(low, child).is_err());

    // Only its own parent stops a child.
    let stop = |by| {
        fixture.call(
            by,
            ThreadCall::Stop {
                child,
                cancel: true,
            },
        )
    };
    assert!(stop(high).is_err());
    assert!(stop(low).is_ok());
    assert!(!fixture.registry.thread(child).unwrap().has_agent());
    std::thread::sleep(Duration::from_millis(200));
    assert!(reports(&records(&fixture, low)).is_empty());

    // Two levels down is the end.
    let first = fixture.start_child(high, "one").unwrap();
    let second = fixture.start_child(first, "two").unwrap();
    let error = fixture.start_child(second, "three").unwrap_err();
    assert!(error.message().contains("2 levels"), "{error}");

    fs::write(&go, "").unwrap();
}

#[test]
fn a_message_from_a_thread_does_not_resume_a_queue_the_user_stopped() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let sender = fixture.parent(None, AgentAccess::Full);
    let other = fixture.parent(Some("HOLD-IT"), AgentAccess::Full);
    let thread = fixture.registry.thread(other).unwrap();
    thread.prompt("mine").unwrap();
    thread.interrupt().unwrap();
    fixture
        .call(
            sender,
            ThreadCall::Send {
                to: other,
                text: "theirs".to_owned(),
                steer: false,
            },
        )
        .unwrap();
    let queue = thread.info().queue;
    assert!(queue.paused);
    assert_eq!(queue.prompts.len(), 2);
    fs::write(&go, "").unwrap();
}

#[test]
fn a_child_gets_a_worktree_from_the_commit_its_parent_is_at() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let repository = fixture.root.join("repo");
    fs::create_dir_all(&repository).unwrap();
    let git = |at: &Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(at)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&repository, &["init", "-q"]);
    git(&repository, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let directory = |path: &Path| ServerPath(path.as_os_str().as_encoded_bytes().to_vec());
    let project = muxy_protocol::ProjectDescriptor::new(directory(&repository), []);
    let id = project.id;
    fixture
        .registry
        .mutate_project(&muxy_protocol::ProjectIntent {
            operation: OperationId::new(),
            mutation: muxy_protocol::ProjectMutation::Create(project),
        })
        .unwrap();
    let parent = fixture.parent(None, AgentAccess::Full);
    let place = fixture.root.join("repo.child");
    let start = StartFromThread {
        project: Some(id),
        operation: OperationId::new(),
        prompt: "do it".to_owned(),
        title: None,
        model: None,
        effort: None,
        worktree: Some(WorktreeAction::Create {
            project: muxy_protocol::ProjectId::new(),
            directory: directory(&place),
            branch: "atur-do-it".to_owned(),
            base: Some("HEAD".to_owned()),
        }),
        child: true,
    };
    let call = ThreadCall::Start(Box::new(start));
    assert_eq!(call.validate(), Ok(()));
    let AgentReply::Started(info) = fixture.call(parent, call).unwrap() else {
        panic!("not started");
    };
    assert_eq!(
        info.directory,
        directory(&fs::canonicalize(&place).unwrap())
    );
    assert_ne!(info.project, id);
    assert_eq!(
        git(&place, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "atur-do-it"
    );
    assert_eq!(
        git(&place, &["rev-parse", "HEAD"]),
        git(&repository, &["rev-parse", "HEAD"])
    );
}

#[test]
fn agents_get_the_tools_or_a_warning() {
    let fixture = Fixture::memory();
    let (seen, _) = fixture.fake_family();
    let program = fixture.root.join("atur-term");
    let socket = fixture.root.join("server.sock");
    fixture
        .registry
        .threads
        .offer_tools(program.clone(), socket.clone());
    let warned = |id| {
        fixture
            .wait(id, |records| finished(records) == 1)
            .iter()
            .any(|record| matches!(&record.event, ThreadEvent::Warning(warning) if warning.text.contains("without Atur's tools")))
    };
    let without = fixture.start_with(AgentProvider::Claude, Some("a")).id;
    assert!(warned(without));
    assert!(!fs::read_to_string(&seen).unwrap().contains("--mcp-config"));
    fs::write(&program, "").unwrap();
    let with = fixture.start_with(AgentProvider::Claude, Some("a")).id;
    assert!(!warned(with));
    let seen = fs::read_to_string(&seen).unwrap();
    assert!(seen.contains(&format!("\"ATUR_TERM_THREAD_ID\":\"{:x}\"", with.get())));
    assert!(seen.contains(&socket.display().to_string()));
    assert!(!seen.contains("--strict-mcp-config"));
}

/// A cancelled child is stopped, not stuck: its turn ends, its parent hears
/// nothing of that, and it takes and reports the next task once.
#[test]
fn a_child_cancelled_in_its_turn_takes_another_task() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "HOLD-IT").unwrap();
    let thread = fixture.registry.thread(child).unwrap();
    eventually("the child works", || {
        thread.info().state == AgentState::Working
    });
    let stop = ThreadCall::Stop {
        child,
        cancel: true,
    };
    fixture.call(parent, stop).unwrap();
    let info = thread.info();
    assert_eq!(info.state, AgentState::Idle);
    assert!(!thread.has_agent());
    let turns = records(&fixture, child);
    assert!(matches!(
        &turns.iter().rfind(|r| matches!(r.event, ThreadEvent::TurnFinished(_))).unwrap().event,
        ThreadEvent::TurnFinished(end) if end.outcome == muxy_protocol::TurnOutcome::Interrupted
    ));
    let status = fixture.status(parent, child, true);
    assert!(status.settled);
    assert_eq!(status.reports[0].outcome, ThreadOutcome::Interrupted);
    std::thread::sleep(Duration::from_millis(200));
    assert!(reports(&records(&fixture, parent)).is_empty());

    let send = ThreadCall::Send {
        to: child,
        text: "again".to_owned(),
        steer: false,
    };
    fixture.call(parent, send).unwrap();
    fixture.wait(parent, |records| {
        reports(records).len() == 1 && finished(records) == 1
    });
    std::thread::sleep(Duration::from_millis(300));
    let all = records(&fixture, parent);
    let told = reports(&all);
    assert_eq!(told.len(), 1);
    assert!(told[0].text.contains("plain"), "{}", told[0].text);
    fs::write(&go, "").unwrap();
}

/// Every prompt of a thread, by who sent it.
fn prompts(records: &[ThreadRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => Some(match &prompt.from {
                None => format!("user: {}", prompt.text),
                Some(from) if from.origin == PromptOrigin::Report => "report".to_owned(),
                Some(_) => format!("thread: {}", prompt.text),
            }),
            _ => None,
        })
        .collect()
}

fn waits(fixture: &Fixture, id: SessionId) -> Option<(HeldReason, u32)> {
    let held = fixture.registry.thread(id).unwrap().info().held;
    held.map(|held| (held.reason, held.waiting))
}

#[test]
fn what_threads_send_waits_after_the_user_stopped() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let other = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "HOLD-IT").unwrap();
    let thread = fixture.registry.thread(parent).unwrap();
    thread.interrupt().unwrap();
    assert_eq!(waits(&fixture, parent), None);

    fixture.send(other, parent, "into the turn", true);
    assert_eq!(waits(&fixture, parent), Some((HeldReason::Stopped, 1)));
    let told = |id| {
        let warned = |record: &&ThreadRecord| matches!(&record.event, ThreadEvent::Warning(warning) if warning.text.starts_with("You stopped this thread"));
        records(&fixture, id).iter().filter(warned).count()
    };
    assert_eq!(told(parent), 1);
    fs::write(&go, "").unwrap();
    fixture.wait(child, |records| finished(records) == 1);
    eventually("the report waits", || {
        waits(&fixture, parent) == Some((HeldReason::Stopped, 2))
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(prompts(&records(&fixture, parent)).is_empty());

    // The user's prompt goes first, then what waited.
    thread.prompt("hello").unwrap();
    let all = fixture.wait(parent, |records| finished(records) == 3);
    assert_eq!(
        prompts(&all),
        ["user: hello", "thread: into the turn", "report"]
    );
    assert_eq!(told(parent), 1);
    assert_eq!(waits(&fixture, parent), None);

    // Going on without a prompt lets it in too.
    thread.interrupt().unwrap();
    fixture.send(other, parent, "again", false);
    thread.go_on_with_threads().unwrap();
    fixture.wait(parent, |records| finished(records) == 4);
    assert_eq!(waits(&fixture, parent), None);
}

/// A child the user stopped gets no turns from its parent, which hears so
/// once instead of getting the old report again for each message.
#[test]
fn a_parent_hears_that_its_message_waits_for_the_user() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "one").unwrap();
    fixture.wait(parent, |records| reports(records).len() == 1);
    let thread = fixture.registry.thread(child).unwrap();
    thread.interrupt().unwrap();
    fixture.send(parent, child, "two", false);
    let all = fixture.wait(parent, |records| reports(records).len() == 2);
    assert!(reports(&all)[1].text.contains("has to let it go on"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(reports(&records(&fixture, parent)).len(), 2);
    thread.go_on_with_threads().unwrap();
    fixture.wait(parent, |records| reports(records).len() == 3);
    assert_eq!(finished(&records(&fixture, child)), 2);
}

/// Stopped by its parent, a child neither holds the parent's next message
/// nor what the user queued.
#[test]
fn a_parents_stop_is_not_the_users() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "HOLD-IT").unwrap();
    let thread = fixture.registry.thread(child).unwrap();
    thread.prompt("mine").unwrap();
    fixture
        .call(
            parent,
            ThreadCall::Stop {
                child,
                cancel: false,
            },
        )
        .unwrap();
    assert!(!thread.info().queue.paused);
    fixture.send(parent, child, "next", false);
    fs::write(&go, "").unwrap();
    let all = fixture.wait(child, |records| finished(records) == 3);
    assert_eq!(prompts(&all)[1..], ["user: mine", "thread: next"]);
    fixture.wait(parent, |records| reports(records).len() == 1);
}

#[test]
fn a_child_that_leaves_a_server_running_reports_and_again_when_it_ends() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    fixture.registry.threads.children.set_patience(400);
    let parent = fixture.parent(None, AgentAccess::Full);
    let held = fixture.start_child(parent, "SUB-IT").unwrap();
    let child = fixture.start_child(parent, "BG-IT").unwrap();
    let all = fixture.wait(parent, |records| reports(records).len() == 1);
    let text = &reports(&all)[0].text;
    assert!(
        text.contains("finished: still runs in the background: Run the suite"),
        "{text}"
    );
    assert!(text.contains("started"), "{text}");
    let status = fixture.status(parent, child, true);
    assert!(status.settled && status.background == 1);
    // A subagent is the agent's own work: it still holds the report.
    std::thread::sleep(Duration::from_millis(600));
    assert!(!fixture.status(parent, held, false).settled);
    assert_eq!(reports(&records(&fixture, parent)).len(), 1);

    fs::write(&go, "").unwrap();
    let told = |records: &[ThreadRecord]| -> usize {
        let of = reports(records);
        of.iter()
            .filter_map(|p| p.from.as_ref())
            .map(|f| f.threads.len())
            .sum()
    };
    let all = fixture.wait(parent, |records| told(records) == 3);
    assert!(reports(&all)[1].text.contains("suite-passed"));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(told(&records(&fixture, parent)), 3);
}

#[test]
fn threads_can_not_keep_each_other_going_forever() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let one = fixture.parent(None, AgentAccess::Full);
    let other = fixture.parent(None, AgentAccess::Full);
    let thread = fixture.registry.thread(other).unwrap();
    thread.set_turns(MAX_TURNS_FROM_THREADS - 1, 0);
    fixture.send(one, other, "the last", false);
    fixture.wait(other, |records| finished(records) == 1);
    fixture.send(one, other, "too many", false);
    fixture.send(one, other, "steered", true);
    assert_eq!(waits(&fixture, other), Some((HeldReason::Turns, 2)));
    std::thread::sleep(Duration::from_millis(200));
    let all = records(&fixture, other);
    assert_eq!(finished(&all), 1);
    let warned = all.iter().filter(|record| {
        matches!(&record.event, ThreadEvent::Warning(warning) if warning.text.contains("50 turns"))
    });
    assert_eq!(warned.count(), 1);
    thread.go_on_with_threads().unwrap();
    fixture.wait(other, |records| finished(records) == 3);
    assert_eq!(waits(&fixture, other), None);
}

#[test]
fn the_whole_tree_shares_its_places() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let root = fixture.parent(None, AgentAccess::Full);
    let done = fixture.start_child(root, "plain").unwrap();
    fixture.wait(root, |records| finished(records) == 1);
    let first = fixture.start_child(root, "HOLD-IT").unwrap();
    let second = fixture.start_child(root, "HOLD-IT").unwrap();
    let started = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..15)
            .map(|n| {
                let (registry, by) = (&fixture.registry, [root, first, second][n % 3]);
                scope.spawn(move || {
                    start_from(registry, by, "HOLD-IT", "Work", n % 2 == 0)
                        .map_err(|error| error.message().to_owned())
                })
            })
            .collect();
        starts
            .into_iter()
            .map(|start| start.join().unwrap())
            .collect::<Vec<_>>()
    });
    let refused: Vec<_> = started.iter().filter_map(|s| s.as_ref().err()).collect();
    assert_eq!(started.len() - refused.len(), MAX_WORKING_BELOW - 2);
    assert!(refused[0].contains("wait_threads"), "{}", refused[0]);
    // Nor by setting one to work again.
    let again = ThreadCall::Send {
        to: done,
        text: "more".to_owned(),
        steer: false,
    };
    assert!(fixture.call(root, again.clone()).is_err());
    // Another tree has its own.
    let elsewhere = fixture.parent(None, AgentAccess::Full);
    fixture.start_child(elsewhere, "plain").unwrap();
    fs::write(&go, "").unwrap();
    eventually("a place is free", || {
        fixture.registry.threads.index.working_below(root) < MAX_WORKING_BELOW
    });
    fixture.call(root, again).unwrap();
}

/// Four parents, each with a child that a server cut off.
fn cut_off(root: &Path) -> Vec<SessionId> {
    let mut fixture = Fixture::persistent(root.to_owned());
    fixture.fake_family();
    let parents: Vec<SessionId> = (0..4)
        .map(|_| fixture.parent(None, AgentAccess::Full))
        .collect();
    for parent in &parents {
        // Its title makes the turn that gets its report wait.
        let child = fixture
            .start_as(*parent, "HOLD-IT", "HOLD-IT", true)
            .unwrap();
        fixture.wait(child, |records| kinds(records).contains(&"started"));
    }
    fixture.keep = true;
    parents
}

#[test]
fn after_a_clean_stop_two_parents_at_a_time_go_on() {
    let root = temp_root();
    let parents = cut_off(&root);
    let fixture = Fixture::persistent(root);
    let (_, go) = fixture.fake_family();
    fixture.registry.resume_delegated_threads();
    let told = || {
        let told = |id: &&SessionId| reports(&records(&fixture, **id)).len() == 1;
        parents.iter().filter(told).count()
    };
    eventually("two go on", || told() == 2);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(told(), 2);
    fs::write(&go, "").unwrap();
    eventually("the others follow", || told() == 4);
}

#[test]
fn after_a_crash_reports_wait_for_the_user() {
    let root = temp_root();
    let parents = cut_off(&root);
    fs::remove_file(root.join("sessions/threads").join(super::super::STOPPED)).unwrap();
    let fixture = Fixture::persistent(root);
    let (_, go) = fixture.fake_family();
    fs::write(&go, "").unwrap();
    fixture.registry.resume_delegated_threads();
    eventually("all are held", || {
        parents
            .iter()
            .all(|id| waits(&fixture, *id) == Some((HeldReason::ServerDied, 1)))
    });
    std::thread::sleep(Duration::from_millis(300));
    for id in &parents {
        assert!(!fixture.registry.thread(*id).unwrap().has_agent());
        assert!(prompts(&records(&fixture, *id)).is_empty());
    }
    let thread = fixture.registry.thread(parents[0]).unwrap();
    thread.prompt("go on").unwrap();
    let all = fixture.wait(parents[0], |records| finished(records) == 2);
    assert_eq!(prompts(&all), ["user: go on", "report"]);
    assert_eq!(waits(&fixture, parents[0]), None);
    assert!(prompts(&records(&fixture, parents[1])).is_empty());
}

/// Continue at the top of a tree lets what the crash holds below go on, but
/// not what the user stopped there.
#[test]
fn going_on_at_the_top_goes_on_below() {
    let root = temp_root();
    let (top, middle, stopped) = {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_family();
        let top = fixture.parent(None, AgentAccess::Full);
        let [middle, stopped] = [0, 1].map(|_| {
            let middle = fixture.start_child(top, "HOLD-IT").unwrap();
            fixture.start_child(middle, "HOLD-IT").unwrap();
            middle
        });
        let user = fixture.registry.thread(stopped).unwrap();
        user.interrupt().unwrap();
        fixture.keep = true;
        (top, middle, stopped)
    };
    fs::remove_file(root.join("sessions/threads").join(super::super::STOPPED)).unwrap();
    let fixture = Fixture::persistent(root);
    let (_, go) = fixture.fake_family();
    fs::write(&go, "").unwrap();
    fixture.registry.resume_delegated_threads();
    eventually("all are held", || {
        waits(&fixture, top).is_some()
            && waits(&fixture, middle) == Some((HeldReason::ServerDied, 1))
            && waits(&fixture, stopped) == Some((HeldReason::Stopped, 1))
    });
    fixture.registry.go_on(top).unwrap();
    for id in [top, middle] {
        fixture.wait(id, |records| !reports(records).is_empty());
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        waits(&fixture, stopped),
        Some((HeldReason::Stopped, 1)),
        "the user's own Stop"
    );
}

/// A turn that took a report with a wait and was cut off gives it back.
#[test]
fn a_report_taken_by_a_turn_that_was_cut_off_comes_again() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(Some("HOLD-IT"), AgentAccess::Full);
    let child = fixture.start_child(parent, "plain").unwrap();
    eventually("the child is done", || {
        fixture.status(parent, child, false).settled
    });
    assert_eq!(fixture.status(parent, child, true).reports.len(), 1);
    let index = &fixture.registry.threads.index;
    assert!(index.took(parent) && !index.owes(parent));
    let thread = fixture.registry.thread(parent).unwrap();
    // As the user's Stop, but at once.
    thread.interrupt().unwrap();
    let agent = thread.stop_agent().unwrap();
    thread.agent_stopped(agent.stop_and_wait(Duration::from_secs(5)));
    eventually("it waits again", || {
        waits(&fixture, parent) == Some((HeldReason::Stopped, 1))
    });
    fs::write(&go, "").unwrap();
    thread.prompt("so?").unwrap();
    let all = fixture.wait(parent, |records| reports(records).len() == 1);
    assert_eq!(prompts(&all)[1..], ["user: so?", "report"]);
    assert!(reports(&all)[0].text.contains("may repeat"));
}

#[test]
fn a_wait_knows_the_threads_above_and_the_gone() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let root = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(root, "one").unwrap();
    let below = fixture.start_child(child, "two").unwrap();
    assert!(fixture.status(below, root, false).above);
    assert!(fixture.status(below, child, false).above);
    assert!(!fixture.status(root, below, false).above);
    fixture.registry.discard(below).unwrap();
    let call = ThreadCall::Status {
        threads: vec![child, below],
        take: true,
    };
    let AgentReply::Statuses(statuses) = fixture.call(root, call).unwrap() else {
        panic!("no statuses");
    };
    assert_eq!(statuses[1].reports[0].outcome, ThreadOutcome::Gone);
    assert!(statuses[1].settled);
}

/// An agent of a server that died may live on for a moment and call the next
/// one.
#[test]
fn only_the_agent_this_server_runs_acts_for_its_thread() {
    let root = temp_root();
    let parent = {
        let mut fixture = Fixture::persistent(root.clone());
        fixture.fake_family();
        fixture.keep = true;
        fixture.parent(Some("plain"), AgentAccess::Full)
    };
    let fixture = Fixture::persistent(root);
    let (seen, _) = fixture.fake_family();
    let error = fixture.start_child(parent, "more").unwrap_err();
    assert!(error.message().contains("no longer"), "{error}");
    assert_eq!(fixture.registry.list_threads().len(), 1);
    fixture
        .registry
        .thread(parent)
        .unwrap()
        .prompt("go on")
        .unwrap();
    fixture.start_child(parent, "more").unwrap();

    // Never refused from the moment it runs, however early it calls.
    for _ in 0..5 {
        fs::write(&seen, "").unwrap();
        let known: Vec<SessionId> = listed(&fixture.registry);
        std::thread::scope(|scope| {
            let (registry, request) = (&fixture.registry, plain_start(&fixture));
            let starting = scope.spawn(move || registry.start_thread(&request, None).unwrap().id);
            eventually("the agent runs", || {
                fs::read_to_string(&seen).unwrap().contains("args")
            });
            let new = listed(registry).into_iter().find(|id| !known.contains(id));
            let call = ThreadCall::Status {
                threads: vec![parent],
                take: false,
            };
            registry.as_thread(new.unwrap(), call).unwrap();
            assert_eq!(starting.join().unwrap(), new.unwrap());
        });
    }
}

fn listed(registry: &Registry) -> Vec<SessionId> {
    let threads = registry.list_threads();
    threads.iter().map(|listing| listing.session).collect()
}

fn plain_start(fixture: &Fixture) -> StartThread {
    StartThread {
        plan: false,
        project: fixture.registry.home_project(),
        operation: OperationId::new(),
        directory: ServerPath(fixture.root.as_os_str().as_encoded_bytes().to_vec()),
        agent: AgentProvider::Claude,
        model: None,
        access: AgentAccess::Ask,
        resume: None,
        prompt: None,
        link: None,
        effort: None,
        fast: false,
        images: Vec::new(),
        origin: None,
    }
}

#[test]
fn reports_have_a_limit_of_their_own() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let thread = fixture.registry.thread(parent).unwrap();
    // A long unattended run.
    thread.set_turns(0, MAX_TURNS_FROM_REPORTS - 1);
    fixture.start_child(parent, "one").unwrap();
    fixture.wait(parent, |records| finished(records) == 1);
    fixture.start_child(parent, "two").unwrap();
    eventually("the next waits", || {
        waits(&fixture, parent) == Some((HeldReason::Turns, 1))
    });
    assert_eq!(finished(&records(&fixture, parent)), 1);
    thread.prompt("go on").unwrap();
    fixture.wait(parent, |records| reports(records).len() == 2);
    assert_eq!(waits(&fixture, parent), None);
}

/// A parent ends its own task, with what its child's children reported to
/// it, but never what the user started in the child.
#[test]
fn a_parent_stops_only_its_own_task() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let child = fixture.start_child(parent, "plain").unwrap();
    fixture.wait(parent, |records| finished(records) == 1);
    let thread = fixture.registry.thread(child).unwrap();
    let stop = |cancel| fixture.call(parent, ThreadCall::Stop { child, cancel });
    thread.prompt("HOLD-IT").unwrap();
    // A message of the parent's behind it doesn't make it the parent's.
    fixture.send(parent, child, "next", false);
    for cancel in [false, true] {
        let error = stop(cancel).unwrap_err();
        assert!(error.message().contains("the user"), "{error}");
    }
    assert!(thread.has_agent());
    assert_eq!(thread.info().queue.prompts.len(), 1);
    fs::write(&go, "").unwrap();
    fixture.wait(child, |records| finished(records) == 3);
    fs::remove_file(&go).unwrap();

    // What the user queues behind the parent's task runs after a cancel, on
    // a new agent.
    fixture.send(parent, child, "HOLD-IT", false);
    thread.prompt("mine").unwrap();
    stop(true).unwrap();
    let all = fixture.wait(child, |records| finished(records) == 5);
    assert_eq!(prompts(&all).last().unwrap(), "user: mine");
    assert!(!thread.info().queue.paused);

    // A turn that a report of its own child started is the parent's task.
    fixture.send(parent, child, "plain", false);
    fixture.wait(child, |records| finished(records) == 6);
    fixture.start_as(child, "plain", "HOLD-IT", true).unwrap();
    fixture.wait(child, |records| reports(records).len() == 1);
    eventually("it works", || thread.info().state == AgentState::Working);
    stop(true).unwrap();
}

#[test]
fn a_child_takes_over_a_model_that_is_not_listed() {
    let fixture = Fixture::memory();
    fixture.fake_family();
    let parent = fixture.parent(None, AgentAccess::Full);
    let thread = fixture.registry.thread(parent).unwrap();
    let settings = ThreadSettings {
        model: Some("haiku".to_owned()),
        effort: Some("odd".to_owned()),
        access: AgentAccess::Full,
        ..ThreadSettings::default()
    };
    thread.configure(settings.clone()).unwrap();
    thread.ensure_agent().unwrap();
    let listed = atur_agent::ModelInfo {
        id: "claude-haiku-5-5".to_owned(),
        label: "Haiku 5.5".to_owned(),
        efforts: vec!["low".to_owned()],
        default_effort: None,
        default: true,
        fast: false,
        service_tiers: Vec::new(),
    };
    let agents = &fixture.registry.threads.agents;
    agents.seed(AgentProvider::Claude, vec![listed]);
    let child = fixture.start_child(parent, "plain").unwrap();
    let info = fixture.registry.thread(child).unwrap().info();
    assert_eq!(info.settings, Some(settings));

    let other = StartFromThread {
        project: None,
        operation: OperationId::new(),
        prompt: "plain".to_owned(),
        title: None,
        model: Some("nope".to_owned()),
        effort: None,
        worktree: None,
        child: true,
    };
    let error = fixture
        .call(parent, ThreadCall::Start(Box::new(other)))
        .unwrap_err();
    assert!(error.message().contains("no model nope"), "{error}");
}

#[test]
fn a_message_counts_in_the_tree_that_gets_it() {
    let fixture = Fixture::memory();
    let (_, go) = fixture.fake_family();
    let root = fixture.parent(None, AgentAccess::Full);
    let idle = fixture.start_child(root, "plain").unwrap();
    fixture.wait(root, |records| finished(records) == 1);
    for _ in 0..MAX_WORKING_BELOW {
        fixture.start_child(root, "HOLD-IT").unwrap();
    }
    let other = fixture.parent(None, AgentAccess::Full);
    let send = |to| {
        let text = "wake up".to_owned();
        let steer = false;
        fixture.call(other, ThreadCall::Send { to, text, steer })
    };
    assert!(send(idle).is_err());
    // The user's own thread is no thread below it.
    send(root).unwrap();
    fs::write(&go, "").unwrap();
}
