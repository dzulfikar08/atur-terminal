//! Naming the end of a turn so a later run can continue from there: Claude
//! Code by the `uuid` of its last assistant message, Codex by its turn ID. A
//! turn that ends on a tool call, or does not complete, names nothing, and
//! the resume arguments reach the agent as the CLI and the app server read
//! them.

use std::path::PathBuf;

use atur_agent::{Adapter, AgentSpec, ClaudeAdapter, CodexAdapter, ThreadEvent, TurnOutcome};
use serde_json::{Value, json};

fn assistant(uuid: &str, block: &Value) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "message": { "id": "msg_1", "role": "assistant", "content": [block] },
        "parent_tool_use_id": null,
    })
}

fn text(uuid: &str) -> Value {
    assistant(uuid, &json!({ "type": "text", "text": "Done." }))
}

fn tool(uuid: &str) -> Value {
    assistant(
        uuid,
        &json!({ "type": "tool_use", "id": "call-1", "name": "Bash", "input": { "command": "ls" } }),
    )
}

fn result(subtype: &str) -> Value {
    json!({ "type": "result", "subtype": subtype, "usage": {} })
}

fn checkpoint(events: &[ThreadEvent]) -> Option<&str> {
    events.iter().find_map(|event| match event {
        ThreadEvent::Checkpoint { token } => Some(token.as_str()),
        _ => None,
    })
}

/// The checkpoint comes right before the turn's end, so the server can pair
/// the two.
fn before_the_end(events: &[ThreadEvent]) -> bool {
    matches!(
        events,
        [
            ..,
            ThreadEvent::Checkpoint { .. },
            ThreadEvent::TurnFinished(TurnOutcome::Completed)
        ]
    )
}

#[test]
fn claude_names_the_last_message_of_a_completed_turn() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("run it");
    adapter.receive(tool("uuid-tool"));
    adapter.receive(text("uuid-text"));
    let end = adapter.receive(result("success"));
    assert_eq!(checkpoint(&end.events), Some("uuid-text"));
    assert!(before_the_end(&end.events));
}

/// A cut after a tool call would leave the call without its result.
#[test]
fn claude_names_nothing_after_a_tool_call_or_a_turn_that_did_not_complete() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("run it");
    adapter.receive(text("uuid-text"));
    adapter.receive(tool("uuid-tool"));
    let end = adapter.receive(result("success"));
    assert_eq!(checkpoint(&end.events), None);
    assert!(
        end.events
            .contains(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );

    adapter.prompt("again");
    adapter.receive(text("uuid-two"));
    let end = adapter.receive(result("error_during_execution"));
    assert_eq!(checkpoint(&end.events), None);

    // An interrupted turn names nothing either.
    adapter.prompt("third");
    adapter.receive(text("uuid-three"));
    adapter.interrupt();
    let end = adapter.receive(result("success"));
    assert_eq!(checkpoint(&end.events), None);
}

/// What a subagent said inside the turn is not the turn's end, and one turn's
/// message is not carried into the next.
#[test]
fn claude_ignores_subagent_messages_and_keeps_turns_apart() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("one");
    adapter.receive(text("uuid-main"));
    let mut sub = text("uuid-sub");
    sub["parent_tool_use_id"] = json!("task-1");
    adapter.receive(sub);
    let end = adapter.receive(result("success"));
    assert_eq!(checkpoint(&end.events), Some("uuid-main"));

    adapter.prompt("two");
    let end = adapter.receive(result("success"));
    assert_eq!(checkpoint(&end.events), None);
}

fn codex(spec: &AgentSpec) -> CodexAdapter {
    let mut adapter = CodexAdapter::new(spec);
    adapter.start();
    adapter
}

#[test]
fn codex_forks_the_thread_at_the_turn_it_is_given() {
    let mut spec = AgentSpec::codex(PathBuf::from("/work"));
    spec.resume = Some("thread-1".to_owned());
    spec.resume_at = Some("turn-3".to_owned());
    let mut adapter = codex(&spec);
    let step = adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    let methods: Vec<&Value> = step.send.iter().map(|m| &m["method"]).collect();
    assert_eq!(methods, ["initialized", "thread/fork"]);
    let fork = &step.send[1];
    assert_eq!(fork["params"]["threadId"], "thread-1");
    assert_eq!(fork["params"]["lastTurnId"], "turn-3");

    // The fork has an ID of its own, which the thread continues with.
    let ready = adapter.receive(
        json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "thread-2" } } }),
    );
    assert!(ready.events.contains(&ThreadEvent::Ready {
        session_id: "thread-2".to_owned()
    }));
    let turn = adapter.prompt("next");
    assert_eq!(turn.send[0]["params"]["threadId"], "thread-2");
}

#[test]
fn codex_resumes_without_forking_when_no_turn_is_named() {
    let mut spec = AgentSpec::codex(PathBuf::from("/work"));
    spec.resume = Some("thread-1".to_owned());
    let mut adapter = codex(&spec);
    let step = adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    assert_eq!(step.send[1]["method"], "thread/resume");
    assert_eq!(step.send[1]["params"].get("lastTurnId"), None);
}

#[test]
fn codex_names_the_turn_it_completed() {
    let mut adapter = codex(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    adapter.prompt("one");
    adapter.receive(json!({
        "jsonrpc": "2.0", "id": 3, "result": { "turn": { "id": "turn-1" } },
    }));
    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "turn": { "id": "turn-1", "status": "completed" } },
    }));
    assert_eq!(checkpoint(&end.events), Some("turn-1"));
    assert!(before_the_end(&end.events));

    adapter.prompt("two");
    adapter.receive(json!({
        "jsonrpc": "2.0", "id": 4, "result": { "turn": { "id": "turn-2" } },
    }));
    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "turn": { "id": "turn-2", "status": "interrupted" } },
    }));
    assert_eq!(checkpoint(&end.events), None);
}
