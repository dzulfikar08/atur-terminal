//! Claude Code subagents. The top-level `assistant` and `user` shapes come
//! from a recorded transcript. A subagent's messages carry the `Task` call's
//! ID as `parent_tool_use_id` (the Agent SDK's documented shape, but no
//! recording has one), so this test builds them by hand.

use atur_agent::{Adapter, ClaudeAdapter, ThreadEvent, ToolKind};
use serde_json::{Value, json};

fn assistant(id: &str, parent: Option<&str>, content: &Value, usage: &Value) -> Value {
    json!({
        "type": "assistant",
        "message": {
            "model": "claude-haiku-5-5", "id": id, "type": "message", "role": "assistant",
            "content": content, "usage": usage,
        },
        "parent_tool_use_id": parent,
        "session_id": "s",
    })
}

fn tool_result(call: &str, parent: Option<&str>, text: &str) -> Value {
    json!({
        "type": "user",
        "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": call, "content": text },
        ] },
        "parent_tool_use_id": parent,
        "session_id": "s",
    })
}

#[test]
fn a_subagents_tool_calls_name_the_task_call_and_stay_out_of_the_meter() {
    let mut adapter = ClaudeAdapter::new();
    adapter.receive(json!({ "type": "system", "subtype": "init", "session_id": "s", "model": "claude-opus-5-5" }));
    adapter.prompt("look around");
    let mut events = Vec::new();
    let mut feed = |message: Value| events.extend(adapter.receive(message).events);

    feed(assistant(
        "m1",
        None,
        &json!([{ "type": "tool_use", "id": "task-1", "name": "Task",
            "input": { "description": "Explore the tests", "subagent_type": "Explore", "prompt": "go" } }]),
        &json!({ "input_tokens": 2, "output_tokens": 10 }),
    ));
    // The subagent's own prompt, its text, its tool call and the result.
    feed(json!({
        "type": "user",
        "message": { "role": "user", "content": "go" },
        "parent_tool_use_id": "task-1", "session_id": "s",
    }));
    feed(assistant(
        "sub-1",
        Some("task-1"),
        &json!([
            { "type": "text", "text": "Reading the tests." },
            { "type": "tool_use", "id": "read-1", "name": "Read", "input": { "file_path": "/work/a.rs" } },
        ]),
        &json!({ "input_tokens": 900_000, "output_tokens": 5 }),
    ));
    feed(tool_result("read-1", Some("task-1"), "fn main() {}"));
    feed(tool_result("task-1", None, "Found two tests."));

    assert_eq!(
        events,
        [
            ThreadEvent::Usage(atur_agent::Usage {
                input_tokens: 2,
                cached_input_tokens: 0,
                output_tokens: 10,
                context_tokens: 12,
                context_window: 1_000_000,
            }),
            ThreadEvent::ToolStarted {
                item: "task-1".to_owned(),
                kind: ToolKind::Subagent,
                title: "Explore the tests".to_owned(),
                parent: None,
            },
            ThreadEvent::ToolStarted {
                item: "read-1".to_owned(),
                kind: ToolKind::Read,
                title: "a.rs".to_owned(),
                parent: Some("task-1".to_owned()),
            },
            ThreadEvent::ToolFinished {
                item: "read-1".to_owned(),
                ok: true,
                output: Some("fn main() {}".to_owned()),
            },
            ThreadEvent::ToolFinished {
                item: "task-1".to_owned(),
                ok: true,
                output: Some("Found two tests.".to_owned()),
            },
        ]
    );
}

#[test]
fn a_subagent_without_a_description_is_titled_by_its_type() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let step = adapter.receive(assistant(
        "m1",
        None,
        &json!([{ "type": "tool_use", "id": "t", "name": "Agent",
            "input": { "subagent_type": "general-purpose", "prompt": "x" } }]),
        &json!({}),
    ));
    assert_eq!(
        step.events,
        [ThreadEvent::ToolStarted {
            item: "t".to_owned(),
            kind: ToolKind::Subagent,
            title: "general-purpose".to_owned(),
            parent: None,
        }]
    );
}
