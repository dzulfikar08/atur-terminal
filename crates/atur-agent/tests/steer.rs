//! Steering a running turn: Claude Code reads the message during the turn,
//! Codex gets `turn/steer`, ACP agents stop the turn and run it next.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use atur_agent::{
    AcpAdapter, Adapter, AgentSpec, ClaudeAdapter, CodexAdapter, ThreadEvent, TurnOutcome,
    UserPrompt,
};
use serde_json::json;

fn steer(text: &str) -> UserPrompt {
    UserPrompt::text(text)
}

fn starts(events: &[ThreadEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, ThreadEvent::TurnStarted))
        .count()
}

fn echo(uuid: &serde_json::Value) -> serde_json::Value {
    json!({ "type": "user", "isReplay": true, "uuid": uuid,
        "message": { "role": "user", "content": "x" }, "parent_tool_use_id": null })
}

fn result() -> serde_json::Value {
    json!({ "type": "result", "subtype": "success", "usage": {} })
}

/// A steer the CLI reads during the turn ends with it; the queue goes on.
#[test]
fn claude_reads_a_steer_during_the_turn() {
    let mut adapter = ClaudeAdapter::new();
    let first = adapter.prompt("one");
    // The prompt's own echo is no steer.
    assert!(
        adapter
            .receive(echo(&first.send[0]["uuid"]))
            .events
            .is_empty()
    );
    let step = adapter.steer(steer("also two"));
    assert_eq!(starts(&step.events), 0);
    assert_eq!(step.send[0]["message"]["content"], "also two");
    assert!(adapter.prompt("queued").send.is_empty());
    let read = adapter.receive(echo(&step.send[0]["uuid"]));
    assert!(read.events.is_empty());
    let end = adapter.receive(result());
    assert!(
        end.events
            .contains(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );
    assert_eq!(end.send[0]["message"]["content"], "queued");
    adapter.receive(result());
    // Without a turn a steer is a prompt.
    let step = adapter.steer(steer("three"));
    assert_eq!(starts(&step.events), 1);
}

/// A steer the turn ended before reading runs as a turn of its own, and a
/// prompt queued meanwhile waits for that turn.
#[test]
fn claude_runs_a_late_steer_as_its_own_turn_before_the_queue() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("one");
    let steered = adapter.steer(steer("late"));
    assert!(adapter.prompt("queued").send.is_empty());
    let end = adapter.receive(result());
    // The steer wasn't read: the queued prompt waits.
    assert!(end.send.is_empty());
    assert_eq!(starts(&end.events), 0);
    let started = adapter.receive(echo(&steered.send[0]["uuid"]));
    assert_eq!(starts(&started.events), 1);
    let end = adapter.receive(result());
    assert_eq!(starts(&end.events), 1);
    assert_eq!(end.send[0]["message"]["content"], "queued");
}

/// Output of the late steer's turn starts it too, echo or not.
#[test]
fn claude_late_steer_output_starts_its_turn() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("one");
    adapter.steer(steer("late"));
    adapter.receive(result());
    let next = adapter.receive(json!({ "type": "assistant", "message": { "id": "m2",
        "content": [{ "type": "text", "text": "ok" }] } }));
    assert_eq!(starts(&next.events), 1);
}

/// A steer that was to run as a turn of its own, or still waits for the
/// turn's ID, fails when the agent exits.
#[test]
fn claude_and_codex_end_unrun_steers_when_the_agent_exits() {
    let mut claude = ClaudeAdapter::new();
    claude.prompt("one");
    claude.steer(steer("late"));
    claude.receive(result());
    assert_eq!(starts(&claude.closed().events), 1);

    let mut codex = codex_in_turn();
    codex.steer(steer("also"));
    assert_eq!(starts(&codex.closed().events), 1);
}

fn codex_in_turn() -> CodexAdapter {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    adapter.prompt("one");
    adapter
}

#[test]
fn codex_steers_with_turn_steer_once_the_turn_is_known() {
    let mut adapter = codex_in_turn();
    // The turn's ID isn't known yet: the steer waits for it.
    assert!(adapter.steer(steer("also")).send.is_empty());
    let known =
        adapter.receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "turn": { "id": "u1" } } }));
    let request = known
        .send
        .iter()
        .find(|message| message["method"] == "turn/steer")
        .unwrap();
    assert_eq!(request["params"]["expectedTurnId"], "u1");
    assert_eq!(request["params"]["input"][0]["text"], "also");
    // Codex accepted it: nothing more.
    let accepted = adapter.receive(json!({ "jsonrpc": "2.0", "id": request["id"], "result": {} }));
    assert!(accepted.send.is_empty() && accepted.events.is_empty());
}

/// A steer Codex refuses, as the turn just ended, runs as a turn.
#[test]
fn codex_runs_a_refused_steer_as_a_turn() {
    let mut adapter = codex_in_turn();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "turn": { "id": "u1" } } }));
    let step = adapter.steer(steer("late"));
    let id = step.send[0]["id"].clone();
    adapter.receive(json!({ "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "threadId": "t1", "turn": { "id": "u1", "status": "completed" } } }));
    let refused = adapter.receive(json!({ "jsonrpc": "2.0", "id": id,
        "error": { "code": -32600, "message": "no active turn" } }));
    let turn = refused
        .send
        .iter()
        .find(|message| message["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn["params"]["input"][0]["text"], "late");
    assert_eq!(starts(&refused.events), 1);
}

#[test]
fn acp_stops_the_turn_and_runs_the_steer_next() {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s1" } }));
    adapter.prompt("one");
    adapter.prompt("queued");
    let step = adapter.steer(steer("now"));
    assert_eq!(step.send[0]["method"], "session/cancel");
    let cancelled = adapter
        .receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "stopReason": "cancelled" } }));
    assert!(
        cancelled
            .events
            .contains(&ThreadEvent::TurnFinished(TurnOutcome::Interrupted))
    );
    let next = &cancelled.send[0];
    assert_eq!(next["method"], "session/prompt");
    assert_eq!(next["params"]["prompt"][0]["text"], "now");
}
