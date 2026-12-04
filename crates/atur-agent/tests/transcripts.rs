//! Replays real agent transcripts (recorded with codex-cli 0.172.0, Claude
//! Code 2.1.332 and Antigravity CLI 1.5.12, then trimmed and scrubbed) through
//! the adapters. A failure after an agent update means its protocol changed.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use atur_agent::{
    AcpAdapter, Adapter, AgentSpec, ApprovalId, ClaudeAdapter, CodexAdapter, Decision,
    FileChangeKind, QuestionAnswer, QuestionPrompt, Step, ThreadEvent, ToolKind, TurnOutcome,
};
use serde_json::{Value, json};

const PROMPT: &str = "Create a file hello.txt containing the word hi, then run `cat hello.txt`.";

fn fixture(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Runs a transcript: queues the prompt, starts, then feeds every message,
/// answering approvals with `decision`. Returns all events and all sent messages.
fn replay(adapter: &mut dyn Adapter, transcript: Vec<Value>, decision: Decision) -> Step {
    let mut all = Step::default();
    let absorb = |step: Step, all: &mut Step| {
        all.events.extend(step.events);
        all.send.extend(step.send);
    };
    absorb(adapter.prompt(PROMPT), &mut all);
    absorb(adapter.start(), &mut all);
    for message in transcript {
        let step = adapter.receive(message);
        let approvals: Vec<ApprovalId> = step
            .events
            .iter()
            .filter_map(|e| match e {
                ThreadEvent::ApprovalRequested(a) => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        absorb(step, &mut all);
        for id in approvals {
            absorb(adapter.answer(&id, decision), &mut all);
        }
    }
    all
}

fn spec(kind: fn(PathBuf) -> AgentSpec) -> AgentSpec {
    kind(PathBuf::from("/work"))
}

fn methods(send: &[Value]) -> Vec<&str> {
    send.iter()
        .filter_map(|m| m.get("method").and_then(Value::as_str))
        .collect()
}

fn text_of(events: &[ThreadEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            ThreadEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn codex_turn_reports_commands_edits_and_the_final_answer() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let all = replay(&mut adapter, fixture("codex_turn.ndjson"), Decision::Allow);

    // The prompt sent before the thread existed goes out once it does.
    assert_eq!(
        methods(&all.send),
        ["initialize", "initialized", "thread/start", "turn/start"]
    );
    let turn = all
        .send
        .iter()
        .find(|m| m["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn["id"], 3);
    assert_eq!(turn["params"]["input"][0]["text"], PROMPT);

    let events = &all.events;
    assert!(matches!(&events[0], ThreadEvent::Ready { session_id } if !session_id.is_empty()));
    assert!(events.contains(&ThreadEvent::TurnStarted));
    assert!(events.iter().any(|e| matches!(e,
        ThreadEvent::ToolStarted { kind: ToolKind::Command, title, .. } if title == "cat hello.txt")));
    assert!(events.iter().any(|e| matches!(e,
        ThreadEvent::FilesChanged { changes, .. }
            if changes[0].path == "/work/hello.txt"
            && changes[0].kind == FileChangeKind::Add
            && changes[0].diff.as_deref() == Some("hi\n"))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::TurnDiff { diff } if diff.contains("+hi")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::Text { text, .. } if text.contains("hello.txt")))
    );
    assert!(text_of(events).contains("hello.txt"));
    assert_eq!(
        events.last(),
        Some(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );
}

#[test]
fn codex_approvals_reply_with_the_users_decision() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let all = replay(
        &mut adapter,
        fixture("codex_approvals.ndjson"),
        Decision::AllowForSession,
    );

    let approvals: Vec<_> = all
        .events
        .iter()
        .filter_map(|e| match e {
            ThreadEvent::ApprovalRequested(a) => Some(a),
            _ => None,
        })
        .collect();
    assert_eq!(approvals.len(), 4);
    assert_eq!(
        approvals
            .iter()
            .filter(|a| a.kind == ToolKind::Edit)
            .count(),
        1
    );
    assert!(
        approvals
            .iter()
            .any(|a| a.kind == ToolKind::Command && a.title == "cat hello.txt")
    );

    let replies: Vec<&Value> = all
        .send
        .iter()
        .filter(|m| m.get("result").is_some())
        .collect();
    assert_eq!(replies.len(), 4);
    for (approval, reply) in approvals.iter().zip(&replies) {
        assert_eq!(reply["id"].to_string(), approval.id.0);
        assert_eq!(reply["result"]["decision"], "acceptForSession");
    }
    // An approval is answered once.
    assert_eq!(
        adapter.answer(&approvals[0].id, Decision::Allow),
        Step::default()
    );
}

#[test]
fn codex_refuses_requests_it_cannot_handle_instead_of_hanging() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let step = adapter.receive(json!({
        "jsonrpc": "2.0", "id": 9, "method": "item/tool/call", "params": {}
    }));
    assert!(step.events.is_empty());
    assert_eq!(step.send[0]["id"], 9);
    assert!(step.send[0]["error"]["message"].is_string());
}

#[test]
fn claude_turn_asks_before_writing_and_reports_the_edit() {
    let mut adapter = ClaudeAdapter::new();
    let all = replay(&mut adapter, fixture("claude_turn.ndjson"), Decision::Allow);
    let events = &all.events;

    // The prompt is written right away; Claude Code queues it itself.
    assert_eq!(all.send[0]["type"], "user");
    assert_eq!(all.send[0]["message"]["content"], PROMPT);
    assert_eq!(all.send[1]["request"]["subtype"], "initialize");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::Ready { session_id } if session_id.len() == 36))
    );
    let approval = events
        .iter()
        .find_map(|e| match e {
            ThreadEvent::ApprovalRequested(a) => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (approval.kind, approval.title.as_str()),
        (ToolKind::Edit, "hello.txt")
    );
    assert!(approval.can_allow_for_session);

    let reply = all
        .send
        .iter()
        .find(|m| m["type"] == "control_response")
        .unwrap();
    assert_eq!(reply["response"]["request_id"], approval.id.0.as_str());
    assert_eq!(reply["response"]["response"]["behavior"], "allow");
    assert_eq!(
        reply["response"]["response"]["updatedInput"]["content"],
        "hi\n"
    );

    assert!(events.iter().any(|e| matches!(e,
        ThreadEvent::FilesChanged { changes, .. }
            if changes[0].path == "/work/hello.txt" && changes[0].kind == FileChangeKind::Add
            && changes[0].diff.as_deref()
                == Some("--- /dev/null\n+++ b//work/hello.txt\n@@ -0,0 +1,1 @@\n+hi\n"))));
    assert!(events.iter().any(|e| matches!(e,
        ThreadEvent::ToolFinished { ok: true, output: Some(out), .. } if out == "hi")));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::Text { text, .. } if text.contains("hello.txt")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::Usage(u) if u.output_tokens > 0))
    );
    assert_eq!(
        events.last(),
        Some(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );
}

#[test]
fn claude_interrupt_ends_the_turn_as_interrupted() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let step = adapter.interrupt();
    assert_eq!(step.send[0]["request"]["subtype"], "interrupt");
    let end = adapter.receive(json!({
        "type": "result", "subtype": "error_during_execution", "is_error": true, "usage": {}
    }));
    assert_eq!(
        end.events.last(),
        Some(&ThreadEvent::TurnFinished(TurnOutcome::Interrupted))
    );
    // No turn, nothing to interrupt.
    assert_eq!(adapter.interrupt(), Step::default());
}

#[test]
fn claude_deny_and_stop_tells_the_cli_to_interrupt() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let asked = adapter.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "rm -rf build" } }
    }));
    let ThreadEvent::ApprovalRequested(approval) = &asked.events[0] else {
        panic!()
    };
    assert_eq!(approval.title, "rm -rf build");
    let reply = adapter.answer(&approval.id, Decision::DenyAndStop);
    assert_eq!(reply.send[0]["response"]["response"]["behavior"], "deny");
    assert_eq!(reply.send[0]["response"]["response"]["interrupt"], true);
}

#[test]
fn acp_agy_turn_streams_text_and_answers_permission_with_the_offered_option() {
    let mut adapter = AcpAdapter::new(&spec(AgentSpec::antigravity));
    let all = replay(
        &mut adapter,
        fixture("acp_agy_turn.ndjson"),
        Decision::Allow,
    );
    let events = &all.events;

    assert_eq!(
        methods(&all.send),
        ["initialize", "session/new", "session/prompt"]
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ThreadEvent::Title(t) if t == "Create And Read File"))
    );
    assert!(
        events.iter().any(|e| matches!(e,
        ThreadEvent::ToolStarted { kind: ToolKind::Edit, title, .. } if title == "File hello.txt"))
    );
    assert!(events.iter().any(|e| matches!(e,
        ThreadEvent::FilesChanged { changes, .. } if changes[0].path == "/work/hello.txt")));

    let approval = events
        .iter()
        .find_map(|e| match e {
            ThreadEvent::ApprovalRequested(a) => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (approval.kind, approval.title.as_str()),
        (ToolKind::Command, "cat hello.txt")
    );
    // agy uses string request IDs; the reply must carry the same one.
    let reply = all.send.iter().find(|m| m.get("result").is_some()).unwrap();
    assert_eq!(reply["id"], "1");
    assert_eq!(
        reply["result"]["outcome"],
        json!({ "outcome": "selected", "optionId": "allow" })
    );

    assert!(text_of(events).contains("verified its contents"));
    assert_eq!(
        events.last(),
        Some(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );
}

#[test]
fn acp_runs_one_prompt_at_a_time_and_cancels_on_deny_and_stop() {
    let mut adapter = AcpAdapter::new(&spec(AgentSpec::antigravity));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s1" } }));

    let first = adapter.prompt("one");
    assert_eq!(methods(&first.send), ["session/prompt"]);
    // A second prompt waits for the first turn.
    assert_eq!(adapter.prompt("two").send, Vec::<Value>::new());

    let asked = adapter.receive(json!({
        "jsonrpc": "2.0", "id": "p1", "method": "session/request_permission",
        "params": { "sessionId": "s1", "toolCall": { "toolCallId": "t1", "kind": "execute", "title": "make" },
                    "options": [{ "optionId": "yes", "kind": "allow_once" }, { "optionId": "no", "kind": "reject_once" }] }
    }));
    let ThreadEvent::ApprovalRequested(approval) = &asked.events[0] else {
        panic!()
    };
    assert!(!approval.can_allow_for_session);
    let reply = adapter.answer(&approval.id, Decision::DenyAndStop);
    assert_eq!(reply.send[0]["result"]["outcome"]["optionId"], "no");
    assert_eq!(reply.send[1]["method"], "session/cancel");
    // Stopping stops the queued prompt too: it ends as its own interrupted turn.
    assert_eq!(
        reply.events,
        [
            ThreadEvent::TurnStarted,
            ThreadEvent::TurnFinished(TurnOutcome::Interrupted)
        ]
    );

    let end = adapter
        .receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "stopReason": "cancelled" } }));
    assert_eq!(
        end.events,
        [ThreadEvent::TurnFinished(TurnOutcome::Interrupted)]
    );
    assert_eq!(end.send, Vec::<Value>::new());
}

/// An Edit result as Claude Code 2.1 writes it (`structuredPatch`); the
/// recorded transcript only holds a Write, so this record is written by hand.
#[test]
fn claude_edit_reports_its_structured_patch_as_a_unified_diff() {
    let mut adapter = ClaudeAdapter::new();
    adapter.receive(json!({
        "type": "assistant",
        "message": { "id": "m1", "content": [{
            "type": "tool_use", "id": "t1", "name": "Edit",
            "input": { "file_path": "/work/a.txt", "old_string": "old", "new_string": "new" },
        }] },
    }));
    let step = adapter.receive(json!({
        "type": "user",
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }] },
        "tool_use_result": {
            "filePath": "/work/a.txt",
            "structuredPatch": [{
                "oldStart": 1, "oldLines": 3, "newStart": 1, "newLines": 3,
                "lines": [" a", "-old", "+new", " b"],
            }],
        },
    }));
    let changes = step
        .events
        .iter()
        .find_map(|e| match e {
            ThreadEvent::FilesChanged { changes, .. } => Some(changes),
            _ => None,
        })
        .unwrap();
    assert_eq!(changes[0].kind, FileChangeKind::Update);
    assert_eq!(
        changes[0].diff.as_deref(),
        Some("--- a//work/a.txt\n+++ b//work/a.txt\n@@ -1,3 +1,3 @@\n a\n-old\n+new\n b\n")
    );
}

fn asked(step: &Step) -> &QuestionPrompt {
    step.events
        .iter()
        .find_map(|event| match event {
            ThreadEvent::QuestionRequested(prompt) => Some(prompt),
            _ => None,
        })
        .unwrap()
}

fn answer(selected: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        selected: selected.iter().map(|label| (*label).to_owned()).collect(),
        text: text.map(str::to_owned),
    }
}

/// Claude Code's `AskUserQuestion` arrives as a permission request; the
/// shape follows the Agent SDK's documentation of the tool's input.
fn claude_asks(adapter: &mut ClaudeAdapter) -> Step {
    adapter.prompt("go");
    adapter.receive(json!({
        "type": "control_request", "request_id": "q1",
        "request": {
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu_1",
            "input": { "questions": [
                { "question": "Which database?", "header": "Database", "multiSelect": false,
                  "options": [
                    { "label": "SQLite", "description": "One file" },
                    { "label": "Postgres", "description": "A server" } ] },
                { "question": "Which extras?", "header": "Extras", "multiSelect": true,
                  "options": [
                    { "label": "Tests", "description": "" },
                    { "label": "Docs", "description": "" } ] },
            ] },
        }
    }))
}

#[test]
fn claude_ask_user_question_is_answered_with_the_users_choices() {
    let mut adapter = ClaudeAdapter::new();
    let step = claude_asks(&mut adapter);
    // A question, not an approval.
    assert!(
        !step
            .events
            .iter()
            .any(|e| matches!(e, ThreadEvent::ApprovalRequested(_)))
    );
    let prompt = asked(&step).clone();
    assert_eq!(prompt.item.as_deref(), Some("toolu_1"));
    assert_eq!(prompt.questions.len(), 2);
    assert_eq!(prompt.questions[0].header, "Database");
    assert_eq!(prompt.questions[0].options[1].label, "Postgres");
    assert_eq!(prompt.questions[0].options[1].description, "A server");
    assert!(!prompt.questions[0].multi_select && prompt.questions[1].multi_select);

    let reply = adapter.answer_question(
        &prompt.id,
        Some(vec![
            answer(&["SQLite"], None),
            answer(&["Tests", "Docs"], Some("and a changelog")),
        ]),
    );
    let response = &reply.send[0]["response"];
    assert_eq!(response["request_id"], "q1");
    assert_eq!(response["response"]["behavior"], "allow");
    let input = &response["response"]["updatedInput"];
    assert_eq!(input["answers"]["Which database?"], "SQLite");
    assert_eq!(
        input["answers"]["Which extras?"],
        "Tests, Docs, and a changelog"
    );
    // The tool's own input stays.
    assert_eq!(input["questions"].as_array().unwrap().len(), 2);
    // A question is answered once.
    assert_eq!(adapter.answer_question(&prompt.id, None), Step::default());
}

#[test]
fn claude_ask_user_question_declined_denies_the_tool_and_a_turn_end_withdraws_it() {
    let mut adapter = ClaudeAdapter::new();
    let prompt = asked(&claude_asks(&mut adapter)).clone();
    let reply = adapter.answer_question(&prompt.id, None);
    let response = &reply.send[0]["response"]["response"];
    assert_eq!(response["behavior"], "deny");
    assert!(response["message"].as_str().unwrap().contains("declined"));
    assert!(response.get("interrupt").is_none());

    // Unanswered, the turn's end withdraws it.
    let mut adapter = ClaudeAdapter::new();
    let prompt = asked(&claude_asks(&mut adapter)).clone();
    let end = adapter.receive(json!({ "type": "result", "subtype": "success", "usage": {} }));
    assert!(
        end.events
            .contains(&ThreadEvent::QuestionResolved(prompt.id.clone()))
    );
    assert_eq!(adapter.answer_question(&prompt.id, None), Step::default());
}

#[test]
fn claude_ask_user_question_without_questions_is_an_ordinary_approval() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let step = adapter.receive(json!({
        "type": "control_request", "request_id": "q2",
        "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": {} }
    }));
    assert!(matches!(step.events[0], ThreadEvent::ApprovalRequested(_)));
}

#[test]
fn claude_ask_user_question_with_two_alike_questions_is_an_ordinary_approval() {
    // Answers are keyed by question text, so one of the two would be lost.
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    let same = json!({ "question": "Which?", "header": "Pick",
                       "options": [{ "label": "A" }], "multiSelect": false });
    let step = adapter.receive(json!({
        "type": "control_request", "request_id": "q3",
        "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                     "input": { "questions": [same.clone(), same] } }
    }));
    assert!(matches!(step.events[0], ThreadEvent::ApprovalRequested(_)));
}

fn codex_asks(adapter: &mut CodexAdapter) -> Step {
    adapter.receive(json!({
        "jsonrpc": "2.0", "id": 12, "method": "item/tool/requestUserInput",
        "params": {
            "threadId": "t", "turnId": "u", "itemId": "call_1", "isBlocking": true,
            "questions": [
                { "id": "db", "header": "Database", "question": "Which database?",
                  "isOther": true, "isSecret": false,
                  "options": [
                    { "label": "SQLite", "description": "One file" },
                    { "label": "Postgres", "description": "A server" } ] },
                { "id": "name", "header": "Name", "question": "Service name?",
                  "options": null },
            ],
        }
    }))
}

#[test]
fn codex_request_user_input_is_answered_by_question_id() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let step = codex_asks(&mut adapter);
    assert!(step.send.is_empty());
    let prompt = asked(&step).clone();
    assert_eq!(prompt.id.0, "12");
    assert_eq!(prompt.item.as_deref(), Some("call_1"));
    assert_eq!(prompt.questions[0].options[0].label, "SQLite");
    // `isOther` and a question without options both take typed text.
    assert!(prompt.questions[0].allow_text && prompt.questions[1].allow_text);
    assert!(prompt.questions[1].options.is_empty());

    let reply = adapter.answer_question(
        &prompt.id,
        Some(vec![
            answer(&["Postgres"], None),
            answer(&[], Some("billing")),
        ]),
    );
    assert_eq!(
        reply.send,
        [json!({
            "jsonrpc": "2.0", "id": 12,
            "result": { "answers": {
                "db": { "answers": ["Postgres"] },
                "name": { "answers": ["billing"] },
            } },
        })]
    );
    assert_eq!(adapter.answer_question(&prompt.id, None), Step::default());
}

#[test]
fn codex_request_user_input_declined_is_an_error_reply() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let prompt = asked(&codex_asks(&mut adapter)).clone();
    let reply = adapter.answer_question(&prompt.id, None);
    assert_eq!(reply.send[0]["id"], 12);
    assert!(reply.send[0].get("result").is_none());
    assert!(reply.send[0]["error"]["message"].is_string());
}

#[test]
fn codex_withdraws_a_question_codex_resolved_itself() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let prompt = asked(&codex_asks(&mut adapter)).clone();
    let step = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "serverRequest/resolved",
        "params": { "threadId": "t", "requestId": 12 }
    }));
    assert_eq!(step.events, [ThreadEvent::QuestionResolved(prompt.id)]);
}

#[test]
fn codex_mcp_elicitation_form_is_answered_with_typed_content() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let step = adapter.receive(json!({
        "jsonrpc": "2.0", "id": "e1", "method": "mcpServer/elicitation/request",
        "params": {
            "threadId": "t", "turnId": null, "serverName": "deploy",
            "mode": "form", "message": "Deploy to production?",
            "requestedSchema": { "type": "object", "properties": {
                "confirm": { "type": "boolean", "title": "Confirm" },
                "region": { "type": "string", "title": "Region",
                    "oneOf": [ { "const": "eu", "title": "Europe" }, { "const": "us", "title": "United States" } ] },
                "tags": { "type": "array", "title": "Tags", "items": { "enum": ["a", "b"], "type": "string" } },
                "count": { "type": "integer", "title": "Replicas" },
                "note": { "type": "string" },
            } },
        }
    }));
    let prompt = asked(&step).clone();
    assert_eq!(prompt.id.0, "e1");
    assert_eq!(prompt.questions.len(), 5);
    // The form's message goes with its first field.
    assert!(prompt.questions[0].text.contains("Deploy to production?"));
    assert_eq!(prompt.questions[0].options.len(), 2);
    // Fields come in the order of their keys.
    let headers: Vec<&str> = prompt.questions.iter().map(|q| q.header.as_str()).collect();
    assert_eq!(headers, ["Confirm", "Replicas", "note", "Region", "Tags"]);
    assert!(prompt.questions[1].options.is_empty() && prompt.questions[1].allow_text);
    assert_eq!(prompt.questions[3].options[1].label, "United States");
    assert!(prompt.questions[4].multi_select);

    let reply = adapter.answer_question(
        &prompt.id,
        Some(vec![
            answer(&["Yes"], None),
            answer(&[], Some("3")),
            answer(&[], None),
            answer(&["United States"], None),
            answer(&["a", "b"], None),
        ]),
    );
    assert_eq!(
        reply.send,
        [json!({
            "jsonrpc": "2.0", "id": "e1",
            "result": { "action": "accept", "content": {
                "confirm": true, "region": "us", "tags": ["a", "b"], "count": 3,
            } },
        })]
    );

    let step = adapter.receive(json!({
        "jsonrpc": "2.0", "id": "e2", "method": "mcpServer/elicitation/request",
        "params": { "threadId": "t", "serverName": "deploy", "mode": "form", "message": "Go?",
            "requestedSchema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } }
    }));
    let reply = adapter.answer_question(&asked(&step).id.clone(), None);
    assert_eq!(
        reply.send,
        [json!({ "jsonrpc": "2.0", "id": "e2", "result": { "action": "decline" } })]
    );
}

#[test]
fn codex_declines_an_elicitation_it_cannot_show() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    let step = adapter.receive(json!({
        "jsonrpc": "2.0", "id": "e3", "method": "mcpServer/elicitation/request",
        "params": { "threadId": "t", "serverName": "auth", "mode": "url",
            "message": "Sign in", "url": "https://example.com", "elicitationId": "x" }
    }));
    assert!(step.events.is_empty());
    assert_eq!(
        step.send,
        [json!({ "jsonrpc": "2.0", "id": "e3", "result": { "action": "decline" } })]
    );
}

#[test]
fn claude_exit_plan_mode_proposes_the_plan_and_denies_the_tool() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("plan it");
    let step = adapter.receive(json!({
        "type": "control_request", "request_id": "p1",
        "request": {
            "subtype": "can_use_tool", "tool_name": "ExitPlanMode", "tool_use_id": "toolu_9",
            "input": { "plan": "# Plan\n\n1. Do the thing\n" },
        }
    }));
    assert_eq!(
        step.events,
        [ThreadEvent::PlanProposed {
            item: "toolu_9".to_owned(),
            text: "# Plan\n\n1. Do the thing\n".to_owned(),
        }]
    );
    // Not an approval; the tool is denied and the turn goes on to its end.
    let response = &step.send[0]["response"];
    assert_eq!(response["request_id"], "p1");
    assert_eq!(response["response"]["behavior"], "deny");
    assert!(
        response["response"]["message"]
            .as_str()
            .unwrap()
            .contains("review the plan")
    );
    assert!(
        adapter
            .answer(&ApprovalId("p1".to_owned()), Decision::Allow)
            .send
            .is_empty()
    );
}

#[test]
fn claude_exit_plan_mode_without_a_plan_is_an_ordinary_approval() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("plan it");
    let step = adapter.receive(json!({
        "type": "control_request", "request_id": "p2",
        "request": {
            "subtype": "can_use_tool", "tool_name": "ExitPlanMode", "tool_use_id": "toolu_9",
            "input": {},
        }
    }));
    assert!(matches!(step.events[0], ThreadEvent::ApprovalRequested(_)));
}

#[test]
fn claude_plan_mode_starts_in_the_plan_permission_mode() {
    let mut spec = AgentSpec::claude(PathBuf::from("/work"));
    spec.plan = true;
    let args = spec.command_args();
    let mode = args.iter().position(|a| a == "--permission-mode").unwrap();
    assert_eq!(args[mode + 1], "plan");
}

#[test]
fn codex_plan_mode_asks_for_the_plan_collaboration_mode_each_turn() {
    let mut codex = AgentSpec::codex(PathBuf::from("/work"));
    codex.plan = true;
    codex.effort = Some("high".to_owned());
    let mut adapter = CodexAdapter::new(&codex);
    adapter.prompt("plan it");
    let start = adapter.start();
    // Plan mode is experimental: the client opts in.
    assert_eq!(
        start.send[0]["params"]["capabilities"]["experimentalApi"],
        true
    );
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    let opened = adapter.receive(json!({
        "jsonrpc": "2.0", "id": 2,
        "result": { "thread": { "id": "t1" }, "model": "gpt-6-luna" },
    }));
    let turn = opened
        .send
        .iter()
        .find(|m| m["method"] == "turn/start")
        .unwrap();
    assert_eq!(
        turn["params"]["collaborationMode"],
        json!({
            "mode": "plan",
            "settings": {
                "model": "gpt-6-luna",
                "reasoning_effort": "high",
                "developer_instructions": null,
            },
        })
    );

    // The completed plan item is the proposed plan.
    let done = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "item/completed",
        "params": { "threadId": "t1", "turnId": "u1",
            "item": { "type": "plan", "id": "plan_1", "text": "# Plan\n- step\n" } },
    }));
    assert_eq!(
        done.events,
        [ThreadEvent::PlanProposed {
            item: "plan_1".to_owned(),
            text: "# Plan\n- step\n".to_owned(),
        }]
    );
}

#[test]
fn codex_without_plan_mode_sends_no_collaboration_mode() {
    let mut adapter = CodexAdapter::new(&spec(AgentSpec::codex));
    adapter.prompt("go");
    let start = adapter.start();
    assert!(start.send[0]["params"].get("capabilities").is_none());
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    let opened = adapter.receive(json!({
        "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" }, "model": "m" },
    }));
    let turn = opened
        .send
        .iter()
        .find(|m| m["method"] == "turn/start")
        .unwrap();
    assert!(turn["params"].get("collaborationMode").is_none());
}

#[test]
fn claude_shows_the_plan_once_and_not_as_a_tool_call() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("plan it");
    let plan = "# Plan\n- step";
    let called = adapter.receive(json!({
        "type": "assistant",
        "message": { "id": "m1", "content": [
            { "type": "tool_use", "id": "toolu_9", "name": "ExitPlanMode", "input": { "plan": plan } },
        ] },
    }));
    assert_eq!(
        called.events,
        [ThreadEvent::PlanProposed {
            item: "toolu_9".to_owned(),
            text: plan.to_owned(),
        }]
    );
    // Its permission request denies the tool without saying it again.
    let asked = adapter.receive(json!({
        "type": "control_request", "request_id": "p1",
        "request": { "subtype": "can_use_tool", "tool_name": "ExitPlanMode",
            "tool_use_id": "toolu_9", "input": { "plan": plan } },
    }));
    assert!(asked.events.is_empty());
    assert_eq!(asked.send[0]["response"]["response"]["behavior"], "deny");
    // The denied call's result is no tool call either.
    let result = adapter.receive(json!({
        "type": "user",
        "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_9", "is_error": true,
              "content": "The user will review the plan." },
        ] },
    }));
    assert!(result.events.is_empty());
}
