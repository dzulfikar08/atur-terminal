//! Agents that speak the Agent Client Protocol, such as `agy acp`.
//!
//! Flow: `initialize`, `session/new` (or `session/load` to continue), then one
//! `session/prompt` request per prompt, which the agent answers when the turn
//! ends. Progress arrives as `session/update` notifications and permission
//! prompts as `session/request_permission` requests. Atur offers no file
//! system or terminal to the agent, so the agent uses its own.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::UserPrompt;
use crate::adapter::{EXITED, drop_queued, fail_prompt, resolve_all};
use crate::json::{at, id_text, owned, str_at, u64_at};
use crate::{
    Adapter, AgentSpec, Approval, ApprovalId, Decision, FileChange, FileChangeKind, Step,
    ThreadEvent, ToolKind, TurnOutcome, Usage,
};

#[derive(Debug)]
struct PendingApproval {
    id: Value,
    /// Option ID by ACP option kind (`allow_once`, `reject_once`, ...).
    options: HashMap<String, String>,
}

#[derive(Debug)]
pub struct AcpAdapter {
    cwd: PathBuf,
    resume: Option<String>,
    next_id: u64,
    initialize_id: Option<u64>,
    session_request_id: Option<u64>,
    prompt_id: Option<u64>,
    session: Option<String>,
    /// While `session/load` replays the old conversation, its updates are not
    /// new events.
    loading: bool,
    queued: Vec<UserPrompt>,
    /// Why the session could not be opened; every prompt fails with it.
    failed: Option<String>,
    /// ACP has no message IDs: each run of text between tool calls is an item.
    text_item: u64,
    finished_tools: HashSet<String>,
    /// Each running tool's latest `content`, which updates may leave out to
    /// mean "unchanged".
    tool_content: HashMap<String, Value>,
    approvals: HashMap<ApprovalId, PendingApproval>,
}

impl AcpAdapter {
    pub fn new(spec: &AgentSpec) -> Self {
        Self {
            cwd: spec.cwd.clone(),
            resume: spec.resume.clone(),
            next_id: 0,
            initialize_id: None,
            session_request_id: None,
            prompt_id: None,
            session: None,
            loading: false,
            queued: Vec::new(),
            failed: None,
            text_item: 0,
            finished_tools: HashSet::new(),
            tool_content: HashMap::new(),
            approvals: HashMap::new(),
        }
    }

    fn request(&mut self, step: &mut Step, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let mut message = json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method });
        message["params"] = params;
        step.send(message);
        self.next_id
    }

    fn send_prompt(&mut self, step: &mut Step, prompt: UserPrompt) {
        if let Some(reason) = &self.failed {
            fail_prompt(step, reason);
            return;
        }
        let Some(session) = self.session.clone() else {
            self.queued.push(prompt);
            return;
        };
        if self.prompt_id.is_some() {
            // ACP runs one prompt at a time; the next waits for this turn.
            self.queued.push(prompt);
            return;
        }
        self.text_item += 1;
        let mut blocks: Vec<Value> = prompt
            .images
            .iter()
            .map(|image| json!({ "type": "image", "mimeType": image.media_type, "data": image.base64() }))
            .collect();
        if !prompt.text.is_empty() || blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": prompt.text }));
        }
        let id = self.request(
            step,
            "session/prompt",
            json!({ "sessionId": session, "prompt": blocks }),
        );
        self.prompt_id = Some(id);
        step.event(ThreadEvent::TurnStarted);
    }

    fn response(&mut self, message: &Value, step: &mut Step) {
        let id = message.get("id").and_then(Value::as_u64);
        let error = message.get("error").map(|e| owned(e, &["message"]));
        if id.is_some() && id == self.initialize_id {
            if let Some(error) = error {
                self.fail(format!("The agent could not start: {error}"), step);
                return;
            }
            let cwd = self.cwd.to_string_lossy().into_owned();
            let request = if let Some(session) = self.resume.clone() {
                self.loading = true;
                self.request(
                    step,
                    "session/load",
                    json!({ "sessionId": session, "cwd": cwd, "mcpServers": [] }),
                )
            } else {
                self.request(step, "session/new", json!({ "cwd": cwd, "mcpServers": [] }))
            };
            self.session_request_id = Some(request);
        } else if id.is_some() && id == self.session_request_id {
            self.loading = false;
            if let Some(error) = error {
                self.fail(
                    format!("The agent could not open the session: {error}"),
                    step,
                );
                return;
            }
            let session = str_at(message, &["result", "sessionId"])
                .map(str::to_owned)
                .or_else(|| self.resume.clone())
                .unwrap_or_default();
            self.session = Some(session.clone());
            step.event(ThreadEvent::Ready {
                session_id: session,
            });
            self.flush_queue(step);
        } else if id.is_some() && id == self.prompt_id {
            self.prompt_id = None;
            let result = message.get("result").unwrap_or(&Value::Null);
            if result.get("usage").is_some() {
                step.event(ThreadEvent::Usage(Usage {
                    input_tokens: u64_at(result, &["usage", "inputTokens"]),
                    cached_input_tokens: u64_at(result, &["usage", "cachedReadTokens"]),
                    output_tokens: u64_at(result, &["usage", "outputTokens"]),
                    ..Usage::default()
                }));
            }
            let outcome = match (error, str_at(result, &["stopReason"])) {
                (Some(error), _) => TurnOutcome::Failed(error),
                (None, Some("cancelled")) => TurnOutcome::Interrupted,
                (None, Some("refusal")) => {
                    TurnOutcome::Failed("The agent refused to continue".to_owned())
                }
                _ => TurnOutcome::Completed,
            };
            self.cancel_approvals(step);
            // Tools the turn left unfinished report nothing more.
            self.tool_content.clear();
            step.event(ThreadEvent::TurnFinished(outcome));
            self.flush_queue(step);
        } else if let Some(error) = error {
            step.event(ThreadEvent::Warning(error));
        }
    }

    fn fail(&mut self, reason: String, step: &mut Step) {
        for _ in std::mem::take(&mut self.queued) {
            fail_prompt(step, &reason);
        }
        self.failed = Some(reason);
    }

    /// ACP requires every pending permission request to be answered with
    /// `cancelled` once the turn is cancelled; an agent waiting on one would
    /// otherwise never end the turn.
    fn cancel_approvals(&mut self, step: &mut Step) {
        for pending in self.approvals.values() {
            step.send(json!({
                "jsonrpc": "2.0",
                "id": pending.id,
                "result": { "outcome": { "outcome": "cancelled" } },
            }));
        }
        resolve_all(step, &mut self.approvals);
    }

    fn flush_queue(&mut self, step: &mut Step) {
        if !self.queued.is_empty() && self.prompt_id.is_none() {
            let prompt = self.queued.remove(0);
            self.send_prompt(step, prompt);
        }
    }

    fn update(&mut self, update: &Value, step: &mut Step) {
        let item = || format!("text-{}", self.text_item);
        match str_at(update, &["sessionUpdate"]) {
            Some("agent_message_chunk") => {
                if str_at(update, &["content", "type"]) == Some("text") {
                    step.event(ThreadEvent::TextDelta {
                        item: item(),
                        delta: owned(update, &["content", "text"]),
                    });
                } else if let Some(content) = update.get("content")
                    && let Some(image) = crate::image::mcp_block(&item(), content)
                {
                    step.event(image);
                }
            }
            Some("agent_thought_chunk") => {
                if str_at(update, &["content", "type"]) == Some("text") {
                    step.event(ThreadEvent::ReasoningDelta {
                        item: item(),
                        delta: owned(update, &["content", "text"]),
                    });
                }
            }
            Some("tool_call") => {
                let tool = owned(update, &["toolCallId"]);
                self.text_item += 1;
                step.event(ThreadEvent::ToolStarted {
                    item: tool,
                    kind: tool_kind(str_at(update, &["kind"])),
                    title: owned(update, &["title"]),
                    parent: None,
                });
                self.tool_status(update, step);
            }
            Some("tool_call_update") => self.tool_status(update, step),
            Some("session_info_update") => {
                if let Some(title) = str_at(update, &["title"]) {
                    step.event(ThreadEvent::Title(title.to_owned()));
                }
            }
            _ => {}
        }
    }

    fn tool_status(&mut self, update: &Value, step: &mut Step) {
        let tool = owned(update, &["toolCallId"]);
        if let Some(content) = update.get("content").filter(|c| !c.is_null())
            && !self.finished_tools.contains(&tool)
        {
            self.tool_content.insert(tool.clone(), content.clone());
        }
        let ok = match str_at(update, &["status"]) {
            Some("completed") => true,
            Some("failed") => false,
            _ => return,
        };
        if !self.finished_tools.insert(tool.clone()) {
            return;
        }
        let content = self.tool_content.remove(&tool);
        let changes: Vec<FileChange> =
            content
                .as_ref()
                .and_then(Value::as_array)
                .map_or_default(|parts| {
                    parts
                        .iter()
                        .filter(|p| str_at(p, &["type"]) == Some("diff"))
                        .map(|p| FileChange {
                            path: owned(p, &["path"]),
                            kind: if crate::diff::is_creation(p) {
                                FileChangeKind::Add
                            } else {
                                FileChangeKind::Update
                            },
                            diff: crate::diff::replaced(&owned(p, &["path"]), p),
                        })
                        .collect()
                });
        if ok && !changes.is_empty() {
            step.event(ThreadEvent::FilesChanged {
                item: tool.clone(),
                changes,
            });
        }
        // Images of the tool's latest content, which holds all of it.
        for part in content
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|p| str_at(p, &["type"]) == Some("content"))
        {
            if let Some(image) = part
                .get("content")
                .and_then(|block| crate::image::mcp_block(&tool, block))
            {
                step.event(image);
            }
        }
        let output = str_at(update, &["rawOutput", "output"]).map(str::to_owned);
        step.event(ThreadEvent::ToolFinished {
            item: tool,
            ok,
            output,
        });
    }

    fn client_request(&mut self, message: &Value, step: &mut Step) {
        let Some(id) = message.get("id").cloned() else {
            return;
        };
        let method = str_at(message, &["method"]).unwrap_or_default();
        if method != "session/request_permission" {
            step.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Atur does not offer {method}") },
            }));
            return;
        }
        let params = message.get("params").unwrap_or(&Value::Null);
        let options: HashMap<String, String> = at(params, &["options"])
            .and_then(Value::as_array)
            .map_or_default(|list| {
                list.iter()
                    .filter_map(|o| {
                        Some((
                            str_at(o, &["kind"])?.to_owned(),
                            str_at(o, &["optionId"])?.to_owned(),
                        ))
                    })
                    .collect()
            });
        let approval = ApprovalId(id_text(&id));
        step.event(ThreadEvent::ApprovalRequested(Approval {
            id: approval.clone(),
            kind: tool_kind(str_at(params, &["toolCall", "kind"])),
            title: owned(params, &["toolCall", "title"]),
            item: str_at(params, &["toolCall", "toolCallId"]).map(str::to_owned),
            can_allow_for_session: options.contains_key("allow_always"),
        }));
        self.approvals
            .insert(approval, PendingApproval { id, options });
    }
}

fn tool_kind(kind: Option<&str>) -> ToolKind {
    match kind {
        Some("execute") => ToolKind::Command,
        Some("edit" | "delete" | "move") => ToolKind::Edit,
        Some("read") => ToolKind::Read,
        Some("search") => ToolKind::Search,
        Some("fetch") => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

impl Adapter for AcpAdapter {
    fn start(&mut self) -> Step {
        let mut step = Step::default();
        let id = self.request(
            &mut step,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                "clientInfo": { "name": "atur", "version": env!("CARGO_PKG_VERSION") },
            }),
        );
        self.initialize_id = Some(id);
        step
    }

    fn receive(&mut self, message: Value) -> Step {
        let mut step = Step::default();
        let has_id = message.get("id").is_some();
        match str_at(&message, &["method"]) {
            Some(_) if has_id => self.client_request(&message, &mut step),
            Some("session/update") if !self.loading => {
                if let Some(update) = at(&message, &["params", "update"]) {
                    self.update(update, &mut step);
                }
            }
            None if has_id => self.response(&message, &mut step),
            Some(_) | None => {}
        }
        step
    }

    fn submit(&mut self, prompt: UserPrompt) -> Step {
        let mut step = Step::default();
        self.send_prompt(&mut step, prompt);
        step
    }

    fn steer(&mut self, prompt: UserPrompt) -> Step {
        let mut step = Step::default();
        let Some(session) = self.session.clone().filter(|_| self.prompt_id.is_some()) else {
            self.send_prompt(&mut step, prompt);
            return step;
        };
        // ACP can't add to a running turn: the turn stops and the steer runs
        // first once it did.
        self.queued.insert(0, prompt);
        step.send(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }));
        self.cancel_approvals(&mut step);
        step
    }

    fn interrupt(&mut self) -> Step {
        let mut step = Step::default();
        if let (Some(session), Some(_)) = (self.session.clone(), self.prompt_id) {
            step.send(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }));
            self.cancel_approvals(&mut step);
            drop_queued(&mut step, &mut self.queued);
        }
        step
    }

    fn answer(&mut self, approval: &ApprovalId, decision: Decision) -> Step {
        let mut step = Step::default();
        let Some(pending) = self.approvals.remove(approval) else {
            return step;
        };
        let wanted: &[&str] = match decision {
            Decision::Allow => &["allow_once"],
            Decision::AllowForSession => &["allow_always", "allow_once"],
            Decision::Deny | Decision::DenyAndStop => &["reject_once", "reject_always"],
        };
        let outcome = wanted
            .iter()
            .find_map(|kind| pending.options.get(*kind))
            .map_or_else(
                || json!({ "outcome": "cancelled" }),
                |option| json!({ "outcome": "selected", "optionId": option }),
            );
        step.send(json!({ "jsonrpc": "2.0", "id": pending.id, "result": { "outcome": outcome } }));
        if decision == Decision::DenyAndStop {
            step.merge(self.interrupt());
        }
        step
    }

    fn closed(&mut self) -> Step {
        let mut step = Step::default();
        resolve_all(&mut step, &mut self.approvals);
        if self.prompt_id.take().is_some() {
            step.event(ThreadEvent::TurnFinished(TurnOutcome::Failed(
                EXITED.to_owned(),
            )));
        }
        self.fail(EXITED.to_owned(), &mut step);
        step
    }
}
