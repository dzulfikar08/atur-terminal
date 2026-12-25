//! Turn and approval edge cases: prompts during a turn, interrupts that race
//! the turn's start, approvals withdrawn by the agent, and agents that fail to
//! start. Each would leave a thread stuck or lose a prompt.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use atur_agent::{
    AcpAdapter, Adapter, AgentSpec, ApprovalId, ClaudeAdapter, CodexAdapter, Decision, Step,
    ThreadEvent, TurnOutcome,
};
use serde_json::{Value, json};

fn methods(step: &Step) -> Vec<&str> {
    step.send
        .iter()
        .filter_map(|m| m["method"].as_str())
        .collect()
}

fn failed_turn(reason_part: &str) -> impl Fn(&[ThreadEvent]) -> bool + '_ {
    move |events| matches!(events, [ThreadEvent::TurnStarted, ThreadEvent::TurnFinished(TurnOutcome::Failed(r))] if r.contains(reason_part))
}

fn codex_ready() -> CodexAdapter {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    adapter
}

#[test]
fn codex_queues_a_prompt_sent_during_a_turn() {
    let mut adapter = codex_ready();
    assert_eq!(methods(&adapter.prompt("one")), ["turn/start"]);
    let second = adapter.prompt("two");
    assert_eq!(second, Step::default());

    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "threadId": "t1", "turn": { "id": "u1", "status": "completed" } }
    }));
    assert_eq!(
        end.events[0],
        ThreadEvent::TurnFinished(TurnOutcome::Completed)
    );
    assert_eq!(end.events[1], ThreadEvent::TurnStarted);
    assert_eq!(end.send[0]["params"]["input"][0]["text"], "two");
}

#[test]
fn codex_interrupt_before_the_turn_id_is_sent_once_it_arrives() {
    let mut adapter = codex_ready();
    let start = adapter.prompt("go");
    let request = start.send[0]["id"].clone();
    // The user stops before Codex answered `turn/start`.
    assert_eq!(adapter.interrupt(), Step::default());
    let reply = adapter
        .receive(json!({ "jsonrpc": "2.0", "id": request, "result": { "turn": { "id": "u7" } } }));
    assert_eq!(methods(&reply), ["turn/interrupt"]);
    assert_eq!(reply.send[0]["params"]["turnId"], "u7");
    // The `turn/started` that follows does not interrupt a second time.
    let started = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/started", "params": { "turn": { "id": "u7" } }
    }));
    assert_eq!(started, Step::default());
}

#[test]
fn codex_failed_start_fails_every_prompt_instead_of_queueing_forever() {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.start();
    adapter.prompt("queued");
    let failed = adapter.receive(
        json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": 1, "message": "not signed in" } }),
    );
    assert!(failed_turn("not signed in")(&failed.events));
    assert!(failed_turn("not signed in")(
        &adapter.prompt("later").events
    ));
}

/// Another Codex can hold a thread for a while (its shared background server
/// after a terminal's `codex` ended): the prompt fails, the next one opens
/// the thread again.
#[test]
fn codex_tries_a_thread_it_could_not_open_again_on_the_next_prompt() {
    let mut spec = AgentSpec::codex(PathBuf::from("/work"));
    spec.resume = Some("t1".to_owned());
    let mut adapter = CodexAdapter::new(&spec);
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.prompt("queued");
    let held = json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": 1, "message": "thread t1 already has an active writer" } });
    assert!(failed_turn("active writer")(&adapter.receive(held).events));

    let again = adapter.prompt("later");
    assert_eq!(methods(&again), ["thread/resume"]);
    assert!(again.events.is_empty());
    let opened = adapter
        .receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "thread": { "id": "t1" } } }));
    assert_eq!(methods(&opened), ["turn/start"]);
    assert!(matches!(
        opened.events.first(),
        Some(ThreadEvent::Ready { .. })
    ));
}

#[test]
fn codex_withdrawn_and_leftover_approvals_are_resolved() {
    let mut adapter = codex_ready();
    adapter.prompt("go");
    for id in [10, 11] {
        adapter.receive(json!({
            "jsonrpc": "2.0", "id": id, "method": "item/fileChange/requestApproval",
            "params": { "threadId": "t1", "turnId": "u1", "itemId": "i" }
        }));
    }
    let withdrawn = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "serverRequest/resolved", "params": { "threadId": "t1", "requestId": 10 }
    }));
    assert_eq!(
        withdrawn.events,
        [ThreadEvent::ApprovalResolved(ApprovalId("10".to_owned()))]
    );
    // A late answer to a withdrawn approval writes nothing.
    assert_eq!(
        adapter.answer(&ApprovalId("10".to_owned()), Decision::Allow),
        Step::default()
    );

    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "turn": { "id": "u1", "status": "interrupted" } }
    }));
    assert_eq!(
        end.events[0],
        ThreadEvent::ApprovalResolved(ApprovalId("11".to_owned()))
    );
    assert_eq!(
        end.events[1],
        ThreadEvent::TurnFinished(TurnOutcome::Interrupted)
    );
}

#[test]
fn claude_runs_queued_prompts_as_turns_of_their_own() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("one");
    assert_eq!(adapter.prompt("two"), Step::default());
    let end = adapter.receive(json!({ "type": "result", "subtype": "success", "usage": {} }));
    let kinds: Vec<_> = end.events.iter().map(std::mem::discriminant).collect();
    assert_eq!(
        kinds[kinds.len() - 2],
        std::mem::discriminant(&ThreadEvent::TurnFinished(TurnOutcome::Completed))
    );
    assert_eq!(end.events.last(), Some(&ThreadEvent::TurnStarted));
    assert_eq!(end.send[0]["message"]["content"], "two");
}

#[test]
fn claude_cancelled_permission_prompt_is_resolved() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    adapter.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    }));
    let cancelled =
        adapter.receive(json!({ "type": "control_cancel_request", "request_id": "r1" }));
    assert_eq!(
        cancelled.events,
        [ThreadEvent::ApprovalResolved(ApprovalId("r1".to_owned()))]
    );
    assert_eq!(cancelled.send, Vec::<Value>::new());
}

#[test]
fn claude_allow_for_session_without_suggestions_is_a_plain_allow() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    adapter.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    }));
    let reply = adapter.answer(&ApprovalId("r1".to_owned()), Decision::AllowForSession);
    let response = &reply.send[0]["response"]["response"];
    assert_eq!(response["behavior"], "allow");
    assert!(response.get("updatedPermissions").is_none());
}

/// "Allow for this thread" holds for the thread's session only: Claude
/// Code suggests saving the rule to the project's settings, which would hold
/// for every later thread there.
#[test]
fn claude_allow_for_session_stays_in_the_session() {
    let mut adapter = ClaudeAdapter::new();
    adapter.prompt("go");
    adapter.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "touch a" },
                     "permission_suggestions": [
                        { "type": "addRules", "rules": [{ "toolName": "Bash", "ruleContent": "touch a" }],
                          "behavior": "allow", "destination": "localSettings" },
                        { "type": "addDirectories", "directories": ["/x"], "destination": "userSettings" }
                     ] }
    }));
    let reply = adapter.answer(&ApprovalId("r1".to_owned()), Decision::AllowForSession);
    let permissions = &reply.send[0]["response"]["response"]["updatedPermissions"];
    let destinations: Vec<&Value> = permissions
        .as_array()
        .into_iter()
        .flatten()
        .map(|permission| &permission["destination"])
        .collect();
    assert_eq!(destinations, [&json!("session"), &json!("session")]);
    assert_eq!(permissions[0]["rules"][0]["ruleContent"], "touch a");
}

/// Tools that change GitHub ask every time: no "for this thread", and an
/// answer that says so is a plain allow.
#[test]
fn claude_tools_that_ask_every_time_are_allowed_once() {
    let mut spec = AgentSpec::claude(PathBuf::from("/work"));
    spec.tools = Some(atur_agent::ToolServer {
        name: "atur".to_owned(),
        program: "/atur-term".to_owned(),
        args: Vec::new(),
        env: Vec::new(),
        allowed: Vec::new(),
        asked: vec!["merge".to_owned()],
    });
    let mut adapter = ClaudeAdapter::for_spec(&spec);
    adapter.prompt("go");
    let asked = adapter.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "mcp__atur__merge", "input": {},
                     "permission_suggestions": [
                        { "type": "addRules", "rules": [{ "toolName": "mcp__atur__merge" }],
                          "behavior": "allow", "destination": "localSettings" }
                     ] }
    }));
    let Some(ThreadEvent::ApprovalRequested(approval)) = asked.events.first() else {
        panic!("{asked:?}");
    };
    assert!(!approval.can_allow_for_session);
    let reply = adapter.answer(&ApprovalId("r1".to_owned()), Decision::AllowForSession);
    let response = &reply.send[0]["response"]["response"];
    assert_eq!(response["behavior"], "allow");
    assert!(response.get("updatedPermissions").is_none());
}

fn acp_ready() -> AcpAdapter {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s1" } }));
    adapter
}

#[test]
fn acp_interrupt_cancels_the_pending_permission_request() {
    let mut adapter = acp_ready();
    adapter.prompt("go");
    adapter.receive(json!({
        "jsonrpc": "2.0", "id": "p1", "method": "session/request_permission",
        "params": { "sessionId": "s1", "toolCall": { "toolCallId": "t1", "kind": "execute", "title": "make" },
                    "options": [{ "optionId": "yes", "kind": "allow_once" }] }
    }));
    let stop = adapter.interrupt();
    assert_eq!(stop.send[0]["method"], "session/cancel");
    assert_eq!(
        stop.send[1],
        json!({ "jsonrpc": "2.0", "id": "p1", "result": { "outcome": { "outcome": "cancelled" } } })
    );
    assert_eq!(
        stop.events,
        [ThreadEvent::ApprovalResolved(ApprovalId("p1".to_owned()))]
    );
}

#[test]
fn acp_failed_session_fails_every_prompt() {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    adapter.start();
    adapter.prompt("queued");
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    let failed = adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -32000, "message": "auth required" } }));
    assert!(failed_turn("auth required")(&failed.events));
    assert!(failed_turn("auth required")(
        &adapter.prompt("later").events
    ));
}

#[test]
fn interrupt_also_ends_queued_prompts() {
    let mut adapter = codex_ready();
    let start = adapter.prompt("one");
    adapter.receive(json!({ "jsonrpc": "2.0", "id": start.send[0]["id"], "result": { "turn": { "id": "u1" } } }));
    adapter.prompt("two");
    let stop = adapter.interrupt();
    assert_eq!(
        stop.events,
        [
            ThreadEvent::TurnStarted,
            ThreadEvent::TurnFinished(TurnOutcome::Interrupted)
        ]
    );
    assert_eq!(methods(&stop), ["turn/interrupt"]);
    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed", "params": { "turn": { "id": "u1", "status": "interrupted" } }
    }));
    assert_eq!(end.send, Vec::<Value>::new());
}

#[test]
fn an_exited_agent_ends_its_turn_queue_and_approvals() {
    let mut claude = ClaudeAdapter::new();
    claude.prompt("one");
    claude.prompt("two");
    claude.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    }));
    let closed = claude.closed();
    assert_eq!(
        closed.events[0],
        ThreadEvent::ApprovalResolved(ApprovalId("r1".to_owned()))
    );
    assert!(matches!(
        &closed.events[1],
        ThreadEvent::TurnFinished(TurnOutcome::Failed(_))
    ));
    assert!(failed_turn("exited")(&closed.events[2..]));
    assert!(failed_turn("exited")(&claude.prompt("later").events));

    let mut codex = codex_ready();
    codex.prompt("one");
    assert!(matches!(
        &codex.closed().events[..],
        [ThreadEvent::TurnFinished(TurnOutcome::Failed(_))]
    ));

    let mut acp = acp_ready();
    acp.prompt("one");
    assert!(matches!(
        &acp.closed().events[..],
        [ThreadEvent::TurnFinished(TurnOutcome::Failed(_))]
    ));
    // Idle agents have nothing to end.
    assert_eq!(acp_ready().closed(), Step::default());
}

#[test]
fn claude_ignores_a_result_without_a_turn() {
    let mut adapter = ClaudeAdapter::new();
    let stray = adapter.receive(json!({ "type": "result", "subtype": "success", "usage": {} }));
    assert!(
        !stray
            .events
            .iter()
            .any(|e| matches!(e, ThreadEvent::TurnFinished(_)))
    );
}

#[test]
fn codex_prompt_sent_after_an_early_interrupt_survives() {
    let mut adapter = codex_ready();
    let start = adapter.prompt("one");
    adapter.interrupt();
    // Sent after the stop, while `turn/start` is still unanswered.
    assert_eq!(adapter.prompt("two"), Step::default());
    let reply = adapter.receive(json!({ "jsonrpc": "2.0", "id": start.send[0]["id"], "result": { "turn": { "id": "u1" } } }));
    assert_eq!(methods(&reply), ["turn/interrupt"]);
    assert_eq!(reply.events, []);
    let end = adapter.receive(json!({
        "jsonrpc": "2.0", "method": "turn/completed", "params": { "turn": { "id": "u1", "status": "interrupted" } }
    }));
    assert_eq!(end.send[0]["params"]["input"][0]["text"], "two");
}

#[test]
fn deny_and_stop_ends_queued_prompts_in_every_adapter() {
    let interrupted = [
        ThreadEvent::TurnStarted,
        ThreadEvent::TurnFinished(TurnOutcome::Interrupted),
    ];

    let mut codex = codex_ready();
    codex.prompt("one");
    codex.prompt("two");
    codex.receive(json!({
        "jsonrpc": "2.0", "id": 10, "method": "item/fileChange/requestApproval",
        "params": { "threadId": "t1", "turnId": "u1", "itemId": "i" }
    }));
    let stop = codex.answer(&ApprovalId("10".to_owned()), Decision::DenyAndStop);
    assert_eq!(stop.events, interrupted);
    assert_eq!(stop.send[0]["result"]["decision"], "cancel");

    let mut claude = ClaudeAdapter::new();
    claude.prompt("one");
    claude.prompt("two");
    claude.receive(json!({
        "type": "control_request", "request_id": "r1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    }));
    let stop = claude.answer(&ApprovalId("r1".to_owned()), Decision::DenyAndStop);
    assert_eq!(stop.events, interrupted);
    let end = claude
        .receive(json!({ "type": "result", "subtype": "error_during_execution", "usage": {} }));
    assert_eq!(end.send, Vec::<Value>::new());
}

#[test]
fn codex_turns_carry_the_chosen_effort() {
    let mut spec = AgentSpec::codex(PathBuf::from("/work"));
    spec.effort = Some("high".to_owned());
    spec.service_tier = Some("fast".to_owned());
    let mut adapter = CodexAdapter::new(&spec);
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    let step = adapter.prompt("one");
    let turn = step
        .send
        .iter()
        .find(|message| message["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn["params"]["effort"], "high");
    assert_eq!(turn["params"]["serviceTier"], "fast");
    // Without a choice, Codex keeps its own.
    let mut plain = codex_ready();
    let step = plain.prompt("one");
    assert!(step.send[0]["params"].get("effort").is_none());
    assert!(step.send[0]["params"].get("serviceTier").is_none());
}

/// Claude Code's reply to `initialize` lists its commands and skills.
#[test]
fn claude_reports_its_commands_once_initialized() {
    let mut adapter = ClaudeAdapter::new();
    let start = adapter.start();
    assert_eq!(start.send[0]["request_id"], "atur-1");
    let step = adapter.receive(json!({ "type": "control_response", "response": {
        "subtype": "success", "request_id": "atur-1",
        "response": { "commands": [{ "name": "review", "description": "Review", "argumentHint": "" }] } } }));
    assert!(matches!(
        step.events.as_slice(),
        [ThreadEvent::Commands(commands)] if commands[0].name == "review"
    ));
    // Other replies carry no commands.
    let other = adapter.receive(json!({ "type": "control_response", "response": {
        "subtype": "success", "request_id": "atur-2", "response": { "commands": [{ "name": "x" }] } } }));
    assert!(other.events.is_empty());
}
