//! Images in tool results and messages become `Image` events with their bytes,
//! never text: Claude's `tool_result` image blocks, Codex's MCP results and
//! viewed images, and ACP image content.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use atur_agent::{
    AcpAdapter, Adapter, AgentSpec, ClaudeAdapter, CodexAdapter, Image, PromptImage, ThreadEvent,
    UserPrompt,
};
use serde_json::json;

/// A 1×1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn png() -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(PNG)
        .unwrap()
}

fn images(events: &[ThreadEvent]) -> Vec<(&str, &Image)> {
    events
        .iter()
        .filter_map(|e| match e {
            ThreadEvent::Image { item, image } => Some((item.as_str(), image)),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_reports_a_read_screenshot_as_bytes_before_the_tool_finishes() {
    let mut adapter = ClaudeAdapter::new();
    adapter.receive(json!({"type": "assistant", "message": {"id": "m1", "content": [
        {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/work/shot.png"}}
    ]}}));
    let step = adapter.receive(json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}
        ]}
    ]}}));
    assert_eq!(
        images(&step.events),
        vec![(
            "t1",
            &Image::Bytes {
                mime: "image/png".to_owned(),
                data: png()
            }
        )]
    );
    assert!(matches!(
        step.events.last(),
        Some(ThreadEvent::ToolFinished { item, ok: true, output: Some(text) })
            if item == "t1" && text.is_empty()
    ));
}

#[test]
fn claude_warns_about_images_it_cannot_keep() {
    let mut adapter = ClaudeAdapter::new();
    let step = adapter.receive(json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "%%%"}},
            {"type": "image", "source": {"type": "base64", "media_type": "text/html", "data": PNG}},
            {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}
        ]}
    ]}}));
    assert!(images(&step.events).is_empty());
    let warnings = step
        .events
        .iter()
        .filter(|e| matches!(e, ThreadEvent::Warning(_)))
        .count();
    assert_eq!(warnings, 3);
}

#[test]
fn codex_reports_mcp_images_and_viewed_files() {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    let step = adapter.receive(json!({"method": "item/completed", "params": {"item": {
        "type": "mcpToolCall", "id": "call_1", "server": "playwright", "tool": "screenshot",
        "status": "completed",
        "result": {"content": [
            {"type": "text", "text": "Took a screenshot"},
            {"type": "image", "data": PNG, "mimeType": "image/png"}
        ]}
    }}}));
    assert_eq!(
        images(&step.events),
        vec![(
            "call_1",
            &Image::Bytes {
                mime: "image/png".to_owned(),
                data: png()
            }
        )]
    );
    let step = adapter.receive(json!({"method": "item/completed", "params": {"item": {
        "type": "imageView", "id": "view_1", "path": "/work/shot.png"
    }}}));
    assert_eq!(
        images(&step.events),
        vec![(
            "view_1",
            &Image::File {
                path: "/work/shot.png".to_owned()
            }
        )]
    );
}

#[test]
fn acp_reports_images_of_finished_tools_and_messages() {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    let image = json!({"type": "image", "data": PNG, "mimeType": "image/png"});
    let step = adapter.receive(json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "s", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tool-1",
            "status": "completed", "content": [{"type": "content", "content": image}]}
    }}));
    assert_eq!(images(&step.events).len(), 1);
    assert_eq!(images(&step.events)[0].0, "tool-1");
    let step = adapter.receive(
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk", "content": image}
        }}),
    );
    assert_eq!(images(&step.events).len(), 1);
}

#[test]
fn acp_keeps_images_sent_before_the_tool_finished() {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    let image = json!({"type": "image", "data": PNG, "mimeType": "image/png"});
    let update = |update: serde_json::Value| {
        json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "s", "update": update}})
    };
    let step = adapter.receive(update(json!({"sessionUpdate": "tool_call_update",
        "toolCallId": "tool-2", "status": "in_progress",
        "content": [{"type": "content", "content": image}]})));
    assert!(images(&step.events).is_empty());
    // The last update leaves `content` out: unchanged.
    let step = adapter.receive(update(json!({"sessionUpdate": "tool_call_update",
        "toolCallId": "tool-2", "status": "completed"})));
    assert_eq!(images(&step.events).len(), 1);
    // A late update of a finished tool reports nothing again.
    let step = adapter.receive(update(json!({"sessionUpdate": "tool_call_update",
        "toolCallId": "tool-2", "status": "completed",
        "content": [{"type": "content", "content": image}]})));
    assert!(images(&step.events).is_empty());
}

fn with_image(text: &str) -> UserPrompt {
    UserPrompt {
        text: text.to_owned(),
        images: vec![PromptImage {
            media_type: "image/png".to_owned(),
            data: png(),
        }],
    }
}

/// Claude Code gets the image as a base64 block before the text, also when
/// the prompt waited for a turn; an image alone has no text block.
#[test]
fn claude_gets_a_prompts_images_before_its_text() {
    let mut adapter = ClaudeAdapter::new();
    let step = adapter.submit(with_image("what is this?"));
    let content = &step.send[0]["message"]["content"];
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["source"]["type"], "base64");
    assert_eq!(content[0]["source"]["media_type"], "image/png");
    assert_eq!(content[0]["source"]["data"], PNG);
    assert_eq!(
        content[1],
        json!({ "type": "text", "text": "what is this?" })
    );
    assert!(adapter.submit(with_image("")).send.is_empty());
    let next = adapter.receive(json!({ "type": "result", "subtype": "success", "usage": {} }));
    let content = &next.send[0]["message"]["content"];
    assert_eq!(content.as_array().map(Vec::len), Some(1));
    assert_eq!(content[0]["type"], "image");
}

#[test]
fn codex_gets_a_prompts_images_as_data_urls() {
    let mut adapter = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    adapter.start();
    // Queued until the thread opens.
    assert!(adapter.submit(with_image("look")).send.is_empty());
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    let step = adapter
        .receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    let turn = step
        .send
        .iter()
        .find(|message| message["method"] == "turn/start")
        .unwrap();
    let input = &turn["params"]["input"];
    assert_eq!(input[0]["type"], "image");
    assert_eq!(input[0]["url"], format!("data:image/png;base64,{PNG}"));
    assert_eq!(input[1], json!({ "type": "text", "text": "look" }));
}

#[test]
fn acp_gets_a_prompts_images_as_image_blocks() {
    let mut adapter = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    adapter.start();
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    adapter.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s1" } }));
    let step = adapter.submit(with_image(""));
    let prompt = &step.send[0]["params"]["prompt"];
    assert_eq!(
        prompt,
        &json!([{ "type": "image", "mimeType": "image/png", "data": PNG }])
    );
}

/// A prompt that waits for the running turn keeps its images.
#[test]
fn codex_and_acp_queued_prompts_keep_their_images() {
    let mut codex = CodexAdapter::new(&AgentSpec::codex(PathBuf::from("/work")));
    codex.start();
    codex.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    codex.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "thread": { "id": "t1" } } }));
    codex.prompt("first");
    assert!(codex.submit(with_image("second")).send.is_empty());
    let next = codex.receive(json!({ "jsonrpc": "2.0", "method": "turn/completed",
        "params": { "threadId": "t1", "turn": { "id": "u1", "status": "completed" } } }));
    let turn = next
        .send
        .iter()
        .find(|message| message["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn["params"]["input"][0]["type"], "image");

    let mut acp = AcpAdapter::new(&AgentSpec::antigravity(PathBuf::from("/work")));
    acp.start();
    acp.receive(json!({ "jsonrpc": "2.0", "id": 1, "result": { "protocolVersion": 1 } }));
    acp.receive(json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s1" } }));
    acp.prompt("first");
    assert!(acp.submit(with_image("second")).send.is_empty());
    let next =
        acp.receive(json!({ "jsonrpc": "2.0", "id": 3, "result": { "stopReason": "end_turn" } }));
    assert_eq!(next.send[0]["params"]["prompt"][0]["type"], "image");
}
