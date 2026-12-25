//! `AgentRun` against stand-in agents written in `sh`: event order, a stuck
//! agent that must not block the caller, and stopping an agent together with
//! the commands it started.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use atur_agent::{AgentKind, AgentRun, AgentSpec, ThreadEvent, TurnOutcome};

/// An ACP agent made of a shell script.
fn sh_agent(script: &str) -> AgentSpec {
    let mut spec = AgentSpec::antigravity(std::env::temp_dir());
    assert_eq!(spec.kind, AgentKind::Acp);
    "sh".clone_into(&mut spec.program);
    spec.args = vec!["-c".to_owned(), script.to_owned()];
    spec
}

fn until_exit(events: &Receiver<ThreadEvent>) -> Vec<ThreadEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let last = matches!(event, ThreadEvent::Exited { .. });
        seen.push(event);
        if last {
            break;
        }
    }
    seen
}

#[test]
fn a_turn_ends_with_the_process_exit_as_the_last_event() {
    let spec = sh_agent(concat!(
        r#"read l; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; "#,
        r#"read l; echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}'; "#,
        r#"read l; echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}'; "#,
        r#"echo 'not json'; "#,
        r#"echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'"#,
    ));
    let (run, events) = AgentRun::start(&spec).unwrap();
    run.prompt("hello").unwrap();
    let seen = until_exit(&events);
    assert_eq!(
        seen[0],
        ThreadEvent::Ready {
            session_id: "s1".to_owned()
        }
    );
    assert_eq!(seen[1], ThreadEvent::TurnStarted);
    assert!(matches!(&seen[2], ThreadEvent::TextDelta { delta, .. } if delta == "hi"));
    assert_eq!(seen[3], ThreadEvent::TurnFinished(TurnOutcome::Completed));
    assert_eq!(seen[4], ThreadEvent::Exited { code: Some(0) });
}

#[test]
fn an_agent_that_dies_mid_turn_ends_the_turn_before_exiting() {
    let spec = sh_agent(concat!(
        r#"read l; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; "#,
        r#"read l; echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}'; "#,
        r#"read l; exit 3"#,
    ));
    let (run, events) = AgentRun::start(&spec).unwrap();
    run.prompt("hello").unwrap();
    let seen = until_exit(&events);
    let n = seen.len();
    assert!(matches!(
        &seen[n - 2],
        ThreadEvent::TurnFinished(TurnOutcome::Failed(_))
    ));
    assert_eq!(seen[n - 1], ThreadEvent::Exited { code: Some(3) });
    // Nothing follows `Exited`: input after it is refused.
    assert!(run.prompt("again").is_err());
    assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
}

#[test]
fn an_agent_that_stops_reading_does_not_block_the_caller() {
    // Never reads its input: a large prompt fills the pipe.
    let (run, events) = AgentRun::start(&sh_agent("sleep 300")).unwrap();
    let big = "x".repeat(4 << 20);
    let started = Instant::now();
    for _ in 0..4 {
        let _ = run.prompt(&big);
        let _ = run.interrupt();
    }
    assert!(started.elapsed() < Duration::from_secs(1));
    run.stop();
    assert!(matches!(
        until_exit(&events).last(),
        Some(ThreadEvent::Exited { .. })
    ));
}

#[test]
fn stop_also_ends_the_commands_the_agent_started() {
    let marker = std::env::temp_dir().join(format!("atur-agent-test-{}", std::process::id()));
    // The agent starts a background command, records its PID, and ignores
    // its closed input, so only the kill ends it.
    let script = format!(
        "sleep 300 & echo $! > {}; trap '' HUP; sleep 300",
        marker.display()
    );
    let (run, events) = AgentRun::start(&sh_agent(&script)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // The shell creates the file before `echo` writes the PID into it.
    let pid = loop {
        let pid = std::fs::read_to_string(&marker).unwrap_or_default();
        if pid.ends_with('\n') {
            break pid.trim().to_owned();
        }
        assert!(Instant::now() < deadline, "the agent wrote no PID");
        std::thread::sleep(Duration::from_millis(20));
    };
    run.stop();
    assert!(matches!(
        until_exit(&events).last(),
        Some(ThreadEvent::Exited { .. })
    ));
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(&proc_dir) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(&marker);
    assert!(!alive(&proc_dir), "the agent's background command survived");
}

/// Running and not a zombie waiting for its parent.
fn alive(proc_dir: &Path) -> bool {
    std::fs::read_to_string(proc_dir.join("stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
    })
}

#[test]
fn a_missing_program_fails_to_start() {
    let mut spec = sh_agent("true");
    "atur-agent-no-such-program".clone_into(&mut spec.program);
    assert!(AgentRun::start(&spec).is_err());
}

#[test]
fn exited_arrives_even_when_a_detached_command_keeps_the_output_open() {
    if std::process::Command::new("setsid")
        .arg("--version")
        .output()
        .is_err()
    {
        return; // `setsid` is a util-linux command; macOS has none.
    }
    let marker = std::env::temp_dir().join(format!("atur-agent-detached-{}", std::process::id()));
    // A command in a session of its own inherits the agent's stdout and
    // outlives the group kill.
    let script = format!(
        "setsid sh -c 'echo $$ > {}; exec sleep 300' & sleep 0.2; exit 0",
        marker.display()
    );
    let (_run, events) = AgentRun::start(&sh_agent(&script)).unwrap();
    let seen = until_exit(&events);
    let pid = std::fs::read_to_string(&marker).unwrap_or_default();
    let _ = std::process::Command::new("kill").arg(pid.trim()).status();
    let _ = std::fs::remove_file(&marker);
    assert_eq!(seen.last(), Some(&ThreadEvent::Exited { code: Some(0) }));
}

/// A Claude Code whose sessions live in the default folder must not inherit
/// a `CLAUDE_CONFIG_DIR` of the server: it would read another global config.
#[test]
fn removed_variables_do_not_reach_the_agent() {
    let out = std::env::temp_dir().join(format!("atur-env-remove-{}", std::process::id()));
    let mut spec = sh_agent(&format!(
        r#"printf '%s %s' "${{HOME-unset}}" "${{ATUR_KEPT-unset}}" > '{}'"#,
        out.display()
    ));
    spec.env_remove = vec!["HOME".to_owned()];
    spec.env = vec![("ATUR_KEPT".to_owned(), "kept".to_owned())];
    let (_run, events) = AgentRun::start(&spec).unwrap();
    until_exit(&events);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "unset kept");
    let _ = std::fs::remove_file(out);
}

/// Claude Code puts each background command in a process group of its own,
/// which killing the agent's group doesn't reach: the agent must get to end
/// them, and whoever stopped it learns whether it did.
#[test]
fn stop_lets_the_agent_end_commands_outside_its_group() {
    let run = |name: &str, on_term: &str| {
        let marker = std::env::temp_dir().join(format!("atur-{name}-{}", std::process::id()));
        // `set -m` gives the background command its own group.
        let script = format!(
            "set -m; sleep 300 & trap '{on_term}' TERM; echo $! > {}; while :; do sleep 0.05; done",
            marker.display()
        );
        // dash, the `sh` of Ubuntu, refuses `set -m` without a terminal.
        let mut spec = sh_agent(&script);
        "bash".clone_into(&mut spec.program);
        let (run, events) = AgentRun::start(&spec).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            let pid = std::fs::read_to_string(&marker).unwrap_or_default();
            if pid.ends_with('\n') {
                break pid.trim().to_owned();
            }
            assert!(Instant::now() < deadline, "the agent wrote no PID");
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = std::fs::remove_file(&marker);
        assert!(run.stop_and_wait(Duration::from_secs(8)));
        until_exit(&events);
        let kill = |signal: &str| {
            let sent = std::process::Command::new("kill")
                .args([signal, &pid])
                .stderr(std::process::Stdio::null())
                .status();
            sent.unwrap().success()
        };
        let survived = kill("-0");
        kill("-9");
        (run.stopped_cleanly(), survived)
    };
    assert_eq!(run("obeys", "kill -9 $!; exit 143"), (true, false));
    // One that ignores the request is killed, and says so.
    assert_eq!(run("ignores", ""), (false, true));
}
