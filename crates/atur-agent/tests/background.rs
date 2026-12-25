//! Background work of Claude Code, replayed from recordings of Claude Code
//! 2.1.353 (trimmed and scrubbed): the turns the CLI starts by itself when a
//! background task ends, and what ran meanwhile.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use atur_agent::{
    Access, Adapter, AgentSpec, BackgroundTask, ClaudeAdapter, Decision, Step, ThreadEvent as E,
    ToolKind,
};
use serde_json::{Value, json};

fn fixture(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Feeds records up to and including the next `result`.
fn until_result(adapter: &mut ClaudeAdapter, records: &mut impl Iterator<Item = Value>) -> Step {
    let mut all = Step::default();
    for record in records {
        let ends = record["type"] == "result";
        let step = adapter.receive(record);
        all.events.extend(step.events);
        all.send.extend(step.send);
        if ends {
            break;
        }
    }
    all
}

/// The turns' borders and the background tasks, without what is said between.
fn outline(events: &[E]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            E::Unprompted => Some("unprompted".to_owned()),
            E::TurnStarted => Some("start".to_owned()),
            E::TurnFinished(outcome) => Some(format!("end {outcome:?}")),
            E::Checkpoint { .. } => Some("checkpoint".to_owned()),
            E::Background(tasks) => Some(format!("background {}", tasks.len())),
            E::ApprovalRequested(_) => Some("asks".to_owned()),
            E::ApprovalResolved(_) => Some("withdrawn".to_owned()),
            _ => None,
        })
        .collect()
}

fn interrupts(step: &Step) -> usize {
    step.send
        .iter()
        .filter(|message| message["request"]["subtype"] == "interrupt")
        .count()
}

#[test]
fn a_finished_background_command_gets_a_turn_of_its_own() {
    let mut adapter = ClaudeAdapter::new();
    let mut records = fixture("claude_background.ndjson").into_iter();
    assert_eq!(outline(&adapter.prompt("go").events), ["start"]);
    let first = until_result(&mut adapter, &mut records);
    assert_eq!(
        outline(&first.events),
        ["background 1", "checkpoint", "end Completed"]
    );
    assert!(first.events.contains(&E::Background(vec![BackgroundTask {
        id: "bqpwa0q18".to_owned(),
        kind: ToolKind::Command,
        title: "Run sleep then echo in background".to_owned(),
    }])));
    let own = until_result(&mut adapter, &mut records);
    assert_eq!(
        outline(&own.events),
        [
            "background 0",
            "unprompted",
            "start",
            "checkpoint",
            "end Completed"
        ]
    );
    // Its text is inside the turn, and the adapter is idle afterwards.
    assert!(own.events.iter().any(
        |event| matches!(event, E::Text { text, .. } if text.contains("finished with exit code 0"))
    ));
    assert_eq!(outline(&adapter.prompt("next").events), ["start"]);
}

/// A prompt sent while the CLI works on its own waits for that turn.
#[test]
fn a_prompt_during_the_clis_own_turn_waits_for_it() {
    let mut adapter = ClaudeAdapter::new();
    let mut records = fixture("claude_background.ndjson").into_iter();
    adapter.prompt("go");
    until_result(&mut adapter, &mut records);
    for record in records.by_ref() {
        if outline(&adapter.receive(record).events).contains(&"start".to_owned()) {
            break;
        }
    }
    let queued = adapter.prompt("next");
    assert!(queued.send.is_empty() && queued.events.is_empty());
    let own = until_result(&mut adapter, &mut records);
    assert_eq!(
        outline(&own.events),
        ["checkpoint", "end Completed", "start"]
    );
    assert_eq!(own.send[0]["message"]["content"], "next");
}

/// A prompt sent when the CLI had begun a turn of its own that the adapter
/// didn't know of: the end of that turn is not the prompt's, and a stop
/// reaches the prompt too.
#[test]
fn the_end_of_the_clis_own_turn_does_not_end_the_prompt_behind_it() {
    let replay = |stop: bool| {
        let mut adapter = ClaudeAdapter::new();
        let mut records = fixture("claude_background_stopped.ndjson").into_iter();
        adapter.prompt("go");
        until_result(&mut adapter, &mut records);
        let prompt = adapter.prompt("Say TWO.");
        assert_eq!(outline(&prompt.events), ["start"]);
        // The recording names the message as its own run did.
        let uuid = prompt.send[0]["uuid"].as_str().unwrap().to_owned();
        let mut records = records.map(|record| {
            let text = record.to_string();
            let text = text.replace("00000000-0000-4000-8000-000000000002", &uuid);
            serde_json::from_str(&text).unwrap()
        });
        if stop {
            assert_eq!(interrupts(&adapter.interrupt()), 1);
        }
        let own = until_result(&mut adapter, &mut records);
        assert_eq!(outline(&own.events), ["background 0"]);
        until_result(&mut adapter, &mut records)
    };
    let end = replay(false);
    assert_eq!(outline(&end.events), ["checkpoint", "end Completed"]);
    assert_eq!(interrupts(&end), 0);
    // The CLI ran the prompt although the user stopped: stopped once more.
    let end = replay(true);
    assert_eq!(outline(&end.events), ["end Interrupted"]);
    assert_eq!(interrupts(&end), 1);
}

/// A background subagent that waits for an approval keeps waiting when the
/// main turn ends, and its messages start no turn.
#[test]
fn a_background_subagents_approval_outlives_the_turn() {
    let mut adapter = ClaudeAdapter::new();
    let mut records = fixture("claude_background_subagent.ndjson").into_iter();
    adapter.prompt("go");
    let first = until_result(&mut adapter, &mut records);
    assert_eq!(
        outline(&first.events),
        ["background 1", "asks", "checkpoint", "end Completed"]
    );
    let asked = first
        .events
        .iter()
        .find_map(|event| match event {
            E::ApprovalRequested(approval) => Some(approval.id.clone()),
            _ => None,
        })
        .unwrap();
    let answer = adapter.answer(&asked, Decision::Allow);
    assert_eq!(answer.send[0]["response"]["request_id"], asked.0);
    let own = until_result(&mut adapter, &mut records);
    assert_eq!(
        outline(&own.events),
        [
            "background 0",
            "unprompted",
            "start",
            "checkpoint",
            "end Completed"
        ]
    );
}

#[test]
fn a_subagent_that_ends_and_an_agent_that_exits_leave_nothing_waiting() {
    let start = || {
        let mut adapter = ClaudeAdapter::new();
        let mut records = fixture("claude_background_subagent.ndjson").into_iter();
        adapter.prompt("go");
        until_result(&mut adapter, &mut records);
        adapter
    };
    let gone = json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": [] });
    assert_eq!(
        outline(&start().receive(gone).events),
        ["withdrawn", "background 0"]
    );
    assert_eq!(outline(&start().closed().events), ["withdrawn"]);
}

/// Claude Code drops a message whose UUID the resumed session has already,
/// and no turn follows.
#[test]
fn no_two_runs_name_a_message_alike() {
    let uuid = || {
        let uuid = ClaudeAdapter::new().prompt("go").send[0]["uuid"].clone();
        assert_eq!(uuid.as_str().unwrap().len(), 36);
        uuid
    };
    assert_ne!(uuid(), uuid());
}

/// A subagent that a background one runs asks under an ID the CLI's list
/// doesn't have (recorded: `task_started` names its `parent_task_id`). One
/// that belongs to nothing any more is denied, so it can't wait for good.
#[test]
fn an_approval_waits_for_the_background_subagent_around_it() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let system = |subtype: &str, more: Value| {
        let mut record = json!({ "type": "system", "subtype": subtype });
        for (key, value) in more.as_object().unwrap() {
            record[key] = value.clone();
        }
        record
    };
    let ask = |id: &str, agent: &str| {
        json!({ "type": "control_request", "request_id": id, "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "input": {}, "agent_id": agent } })
    };
    adapter.receive(system(
        "background_tasks_changed",
        json!({ "tasks": [{ "task_id": "outer", "task_type": "local_agent", "description": "x" }] }),
    ));
    adapter.receive(system(
        "task_started",
        json!({ "task_id": "inner", "parent_task_id": "outer" }),
    ));
    adapter.receive(ask("q-inner", "inner"));
    adapter.receive(ask("q-gone", "gone"));
    let end = adapter.receive(json!({ "type": "result", "subtype": "success", "usage": {} }));
    assert_eq!(outline(&end.events), ["withdrawn", "end Completed"]);
    assert_eq!(end.send.len(), 1);
    let denied = &end.send[0]["response"];
    assert_eq!(denied["request_id"], "q-gone");
    assert_eq!(denied["response"]["behavior"], "deny");
    let after = adapter.receive(system("background_tasks_changed", json!({ "tasks": [] })));
    assert_eq!(outline(&after.events), ["withdrawn", "background 0"]);
    assert_eq!(after.send[0]["response"]["request_id"], "q-inner");
}

#[test]
fn a_running_agent_takes_new_settings_but_never_more_access_than_it_can() {
    let mut spec = AgentSpec::claude(PathBuf::from("/work"));
    spec.access = Access::Full;
    spec.plan = true;
    let mut adapter = ClaudeAdapter::for_spec(&spec);
    let modes = |step: &Step| step.send[0]["request"]["mode"].clone();
    spec.plan = false;
    spec.model = Some("claude-sonnet-5-5".to_owned());
    let (step, all) = adapter.configure(&spec);
    assert_eq!((modes(&step), all), (json!("acceptEdits"), false));
    assert_eq!(step.send[1]["request"]["model"], "claude-sonnet-5-5");
    let mut adapter = ClaudeAdapter::for_spec(&spec);
    let (step, all) = adapter.configure(&spec);
    assert_eq!((modes(&step), all), (json!("bypassPermissions"), true));
}

/// Each reply is one item, also after a thinking block: its whole text
/// replaces what streamed instead of repeating it.
#[test]
fn a_reply_after_thinking_is_not_said_twice() {
    let mut adapter = ClaudeAdapter::new();
    let _ = adapter.start();
    let _ = adapter.prompt("go");
    let events: Vec<E> = fixture("claude_background.ndjson")
        .into_iter()
        .flat_map(|record| adapter.receive(record).events)
        .collect();
    let mut streamed: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let mut whole = 0;
    for event in &events {
        match event {
            E::TextDelta { item, delta } => streamed.entry(item).or_default().push_str(delta),
            E::Text { item, text } => {
                assert_eq!(streamed.get(item.as_str()), Some(text), "{item}");
                whole += 1;
            }
            _ => {}
        }
    }
    assert_eq!(whole, streamed.len());
    assert!(streamed.keys().any(|item| item.ends_with(":1")));
}

/// The CLI lists a `Monitor` watch like a command, but the agent goes on
/// after each of its lines.
#[test]
fn a_watch_is_not_listed_as_a_command() {
    let mut adapter = ClaudeAdapter::new();
    let _ = adapter.start();
    let _ = adapter.prompt("watch");
    let task = json!({"task_id": "b1", "task_type": "local_bash", "description": "Ticks"});
    let mut kinds = Vec::new();
    for record in [
        json!({"type": "assistant", "message": {"id": "m1", "content": [
            {"type": "tool_use", "id": "t1", "name": "Monitor", "input": {}}]}}),
        json!({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]}),
        json!({"type": "system", "subtype": "task_started", "task_id": "b1", "tool_use_id": "t1"}),
    ] {
        for event in adapter.receive(record).events {
            if let E::Background(tasks) = event {
                kinds.push(tasks[0].kind);
            }
        }
    }
    assert_eq!(kinds, [ToolKind::Command, ToolKind::Other]);
}

/// Whole texts that didn't stream never take each other's place.
#[test]
fn whole_texts_of_one_message_stay_apart() {
    let mut adapter = ClaudeAdapter::new();
    let _ = adapter.start();
    let _ = adapter.prompt("go");
    let text = |text: &str| {
        json!({"type": "assistant", "message": {"id": "m1", "content": [
            {"type": "text", "text": text}]}})
    };
    let stream = |event: Value| json!({"type": "stream_event", "event": event});
    let mut items = Vec::new();
    for record in [
        stream(json!({"type": "message_start", "message": {"id": "m1"}})),
        stream(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "one"}})),
        text("one"),
        text("two"),
        text("three"),
    ] {
        for event in adapter.receive(record).events {
            if let E::Text { item, .. } = event {
                items.push(item);
            }
        }
    }
    assert_eq!(items, ["m1:0", "m1:1", "m1:2"]);
}
