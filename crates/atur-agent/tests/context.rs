//! Context size, compaction and usage limits, as Claude Code and Codex report
//! them. The Claude result, `system` and `assistant` shapes come from a
//! recorded transcript; `rate_limit_event` is the Agent SDK's shape and has
//! no recording. Codex's follow its generated app-server schema.

use std::path::PathBuf;

use atur_agent::{
    Adapter, AgentSpec, ClaudeAdapter, CodexAdapter, Compaction, ThreadEvent, Usage, UsageLimit,
    claude_context_window,
};
use serde_json::json;

fn assistant(usage: &serde_json::Value) -> serde_json::Value {
    json!({
        "type": "assistant",
        "message": { "id": "m1", "content": [], "usage": usage },
    })
}

#[test]
fn claude_context_is_the_latest_message_not_the_turns_total() {
    let mut adapter = ClaudeAdapter::new();
    adapter.receive(json!({ "type": "system", "subtype": "init", "session_id": "s", "model": "claude-opus-5-5" }));
    adapter.prompt("go");
    let first = adapter.receive(assistant(&json!({
        "input_tokens": 2, "cache_creation_input_tokens": 49_992,
        "cache_read_input_tokens": 0, "output_tokens": 16,
    })));
    assert_eq!(
        first.events,
        [ThreadEvent::Usage(Usage {
            input_tokens: 49_994,
            cached_input_tokens: 0,
            output_tokens: 16,
            context_tokens: 50_010,
            context_window: 1_000_000,
        })]
    );
    adapter.receive(assistant(&json!({
        "input_tokens": 2, "cache_creation_input_tokens": 89,
        "cache_read_input_tokens": 50_135, "output_tokens": 26,
    })));
    // The result sums the whole turn's requests; the context is not that.
    let end = adapter.receive(json!({
        "type": "result", "subtype": "success",
        "usage": { "input_tokens": 6, "cache_creation_input_tokens": 50_224,
                   "cache_read_input_tokens": 100_127, "output_tokens": 200 },
        "modelUsage": { "claude-opus-5-5": { "contextWindow": 1_000_000 } },
    }));
    assert_eq!(
        end.events[0],
        ThreadEvent::Usage(Usage {
            input_tokens: 150_357,
            cached_input_tokens: 100_127,
            output_tokens: 200,
            context_tokens: 50_252,
            context_window: 1_000_000,
        })
    );
}

#[test]
fn claude_window_follows_the_model_until_a_result_says() {
    assert_eq!(claude_context_window(None), 200_000);
    assert_eq!(claude_context_window(Some("claude-opus-5-5")), 1_000_000);
    assert_eq!(claude_context_window(Some("claude-sonnet-5-5")), 1_000_000);
    assert_eq!(claude_context_window(Some("claude-fable-5-2")), 1_000_000);
    assert_eq!(claude_context_window(Some("claude-haiku-5-5")), 200_000);
    assert_eq!(claude_context_window(Some("claude-opus-4-1")), 200_000);
    assert_eq!(
        claude_context_window(Some("claude-opus-4-1[1m]")),
        1_000_000
    );
    assert_eq!(
        claude_context_window(Some("claude-opus-5-5[1m]")),
        1_000_000
    );
    let mut spec = AgentSpec::claude(PathBuf::from("/work"));
    spec.model = Some("claude-opus-5-5[1m]".to_owned());
    let mut adapter = ClaudeAdapter::for_spec(&spec);
    adapter.prompt("go");
    let step = adapter.receive(assistant(
        &json!({ "input_tokens": 10, "output_tokens": 5 }),
    ));
    assert!(matches!(
        step.events[..],
        [ThreadEvent::Usage(Usage {
            context_window: 1_000_000,
            ..
        })]
    ));
}

#[test]
fn claude_compact_boundary_is_an_event() {
    let mut adapter = ClaudeAdapter::new();
    let step = adapter.receive(json!({
        "type": "system", "subtype": "compact_boundary",
        "compact_metadata": { "trigger": "auto", "pre_tokens": 167_000 },
    }));
    assert_eq!(
        step.events,
        [ThreadEvent::Compacted(Compaction {
            automatic: true,
            tokens_before: 167_000,
        })]
    );
    let manual = adapter.receive(json!({
        "type": "system", "subtype": "compact_boundary",
        "compact_metadata": { "trigger": "manual", "pre_tokens": 1 },
    }));
    assert!(matches!(
        manual.events[..],
        [ThreadEvent::Compacted(Compaction {
            automatic: false,
            ..
        })]
    ));
}

#[test]
fn claude_reports_only_warnings_and_rejections_once() {
    let mut adapter = ClaudeAdapter::new();
    let event = |status: &str| {
        json!({ "type": "rate_limit_event", "rate_limit_info": {
            "status": status, "resetsAt": 1_800_000_000, "rateLimitType": "five_hour",
            "utilization": 0.85,
        } })
    };
    assert_eq!(adapter.receive(event("allowed")).events, []);
    let warning = adapter.receive(event("allowed_warning"));
    assert_eq!(
        warning.events,
        [ThreadEvent::UsageLimit(UsageLimit {
            reached: false,
            used_percent: 85,
            resets_at: 1_800_000_000,
        })]
    );
    assert_eq!(adapter.receive(event("allowed_warning")).events, []);
    assert!(matches!(
        adapter.receive(event("rejected")).events[..],
        [ThreadEvent::UsageLimit(UsageLimit { reached: true, .. })]
    ));
}

#[test]
fn claude_result_window_skips_a_subagents_model() {
    let mut adapter = ClaudeAdapter::new();
    adapter.receive(
        json!({ "type": "system", "subtype": "init", "session_id": "s", "model": "alias" }),
    );
    adapter.prompt("go");
    adapter.receive(json!({
        "type": "assistant",
        "message": { "id": "m1", "model": "claude-opus-4-1", "content": [], "usage": {} },
    }));
    let end = adapter.receive(json!({
        "type": "result", "subtype": "success",
        "modelUsage": {
            "claude-haiku-4-5": { "contextWindow": 200_000 },
            "claude-opus-4-1": { "contextWindow": 500_000 },
        },
    }));
    assert!(matches!(
        end.events[0],
        ThreadEvent::Usage(Usage {
            context_window: 500_000,
            ..
        })
    ));
    // Without a matching message either, the largest window wins.
    let mut adapter = ClaudeAdapter::new();
    let end = adapter.receive(json!({
        "type": "result", "subtype": "success",
        "modelUsage": {
            "a": { "contextWindow": 200_000 },
            "b": { "contextWindow": 1_000_000 },
        },
    }));
    assert!(matches!(
        end.events[0],
        ThreadEvent::Usage(Usage {
            context_window: 1_000_000,
            ..
        })
    ));
}

#[test]
fn claude_warns_again_after_recovery_or_a_new_period() {
    let mut adapter = ClaudeAdapter::new();
    let event = |status: &str, resets: u64| {
        json!({ "type": "rate_limit_event", "rate_limit_info": {
            "status": status, "resetsAt": resets, "utilization": 0.85,
        } })
    };
    assert_eq!(
        adapter
            .receive(event("allowed_warning", 1_800_000_000))
            .events
            .len(),
        1
    );
    assert_eq!(
        adapter
            .receive(event("allowed_warning", 1_800_000_000))
            .events,
        []
    );
    assert_eq!(
        adapter
            .receive(event("allowed_warning", 1_800_100_000))
            .events
            .len(),
        1
    );
    assert_eq!(adapter.receive(event("allowed", 1_800_100_000)).events, []);
    assert_eq!(
        adapter
            .receive(event("allowed_warning", 1_800_100_000))
            .events
            .len(),
        1
    );
    // Milliseconds are read as seconds.
    let mut adapter = ClaudeAdapter::new();
    let ms = adapter.receive(event("rejected", 1_800_000_000_000));
    assert!(matches!(
        ms.events[..],
        [ThreadEvent::UsageLimit(UsageLimit {
            resets_at: 1_800_000_000,
            ..
        })]
    ));
}

fn codex_ready() -> CodexAdapter {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    adapter
}

fn notify(
    adapter: &mut CodexAdapter,
    method: &str,
    params: impl Into<serde_json::Value>,
) -> Vec<ThreadEvent> {
    adapter
        .receive(json!({ "jsonrpc": "2.0", "method": method, "params": params.into() }))
        .events
}

#[test]
fn codex_context_is_the_last_request_over_the_models_window() {
    let mut adapter = codex_ready();
    let events = notify(
        &mut adapter,
        "thread/tokenUsage/updated",
        json!({ "threadId": "t1", "turnId": "u1", "tokenUsage": {
            "total": { "inputTokens": 900, "cachedInputTokens": 400, "outputTokens": 100,
                       "reasoningOutputTokens": 10, "totalTokens": 1000 },
            "last": { "inputTokens": 300, "cachedInputTokens": 200, "outputTokens": 50,
                      "reasoningOutputTokens": 0, "totalTokens": 350 },
            "modelContextWindow": 258_400,
        } }),
    );
    assert_eq!(
        events,
        [ThreadEvent::Usage(Usage {
            input_tokens: 900,
            cached_input_tokens: 400,
            output_tokens: 100,
            context_tokens: 350,
            context_window: 258_400,
        })]
    );
}

#[test]
fn codex_compaction_is_reported_once_whichever_way_it_is_told() {
    let mut adapter = codex_ready();
    let item = notify(
        &mut adapter,
        "item/completed",
        json!({ "threadId": "t1", "turnId": "u1",
                "item": { "id": "c1", "type": "contextCompaction" } }),
    );
    assert_eq!(item, [ThreadEvent::Compacted(Compaction::default())]);
    let legacy = notify(
        &mut adapter,
        "thread/compacted",
        json!({ "threadId": "t1", "turnId": "u1" }),
    );
    assert_eq!(legacy, []);
    let next = notify(
        &mut adapter,
        "thread/compacted",
        json!({ "threadId": "t1", "turnId": "u2" }),
    );
    assert_eq!(next, [ThreadEvent::Compacted(Compaction::default())]);
}

#[test]
fn codex_rate_limits_are_events_when_near_or_reached_and_not_every_update() {
    let mut adapter = codex_ready();
    let update = |primary: u64, secondary: u64, reached: serde_json::Value| {
        json!({ "rateLimits": {
            "primary": { "usedPercent": primary, "windowDurationMins": 300, "resetsAt": 1_800_000_000 },
            "secondary": { "usedPercent": secondary, "windowDurationMins": 10_080, "resetsAt": 1_800_500_000 },
            "rateLimitReachedType": reached,
        } })
    };
    let method = "account/rateLimits/updated";
    assert_eq!(
        notify(&mut adapter, method, update(40, 20, json!(null))),
        []
    );
    assert_eq!(
        notify(&mut adapter, method, update(40, 85, json!(null))),
        [ThreadEvent::UsageLimit(UsageLimit {
            reached: false,
            used_percent: 85,
            resets_at: 1_800_500_000,
        })]
    );
    // 86% is the same step of the same warning.
    assert_eq!(
        notify(&mut adapter, method, update(40, 86, json!(null))),
        []
    );
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(100, 86, json!("rate_limit_reached"))
        ),
        [ThreadEvent::UsageLimit(UsageLimit {
            reached: true,
            used_percent: 100,
            resets_at: 1_800_000_000,
        })]
    );
}

#[test]
fn codex_compaction_without_a_turn_id_is_the_running_turns() {
    let mut adapter = codex_ready();
    notify(
        &mut adapter,
        "turn/started",
        json!({ "threadId": "t1", "turn": { "id": "u1" } }),
    );
    let legacy = notify(
        &mut adapter,
        "thread/compacted",
        json!({ "threadId": "t1" }),
    );
    assert_eq!(legacy, [ThreadEvent::Compacted(Compaction::default())]);
    let item = notify(
        &mut adapter,
        "item/completed",
        json!({ "threadId": "t1", "turnId": "u1",
                "item": { "id": "c1", "type": "contextCompaction" } }),
    );
    assert_eq!(item, []);
    let item_first = notify(
        &mut adapter,
        "item/completed",
        json!({ "threadId": "t1", "item": { "id": "c2", "type": "contextCompaction" } }),
    );
    assert_eq!(item_first, []);
}

#[test]
fn codex_rate_limits_take_fractions_and_warn_again_after_recovery() {
    let mut adapter = codex_ready();
    let update = |primary: serde_json::Value, resets: serde_json::Value| {
        json!({ "rateLimits": {
            "primary": { "usedPercent": primary, "windowDurationMins": 300, "resetsAt": resets },
            "secondary": null,
            "rateLimitReachedType": null,
        } })
    };
    let method = "account/rateLimits/updated";
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(json!(83.7), json!(1_800_000_000.0))
        ),
        [ThreadEvent::UsageLimit(UsageLimit {
            reached: false,
            used_percent: 84,
            resets_at: 1_800_000_000,
        })]
    );
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(json!(84.1), json!(1_800_000_000))
        ),
        []
    );
    // A new period is a new state.
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(json!(84), json!(1_800_900_000))
        )
        .len(),
        1
    );
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(json!(10), json!(1_800_900_000))
        ),
        []
    );
    assert_eq!(
        notify(
            &mut adapter,
            method,
            update(json!(84), json!(1_800_900_000))
        )
        .len(),
        1
    );
}
