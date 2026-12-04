//! Codex through `codex app-server` (JSON-RPC 2.0, one message per line).
//!
//! Flow: `initialize`, the `initialized` notification, `thread/start` (or
//! `thread/resume`), then one `turn/start` per prompt. Progress arrives as
//! `item/*` and `turn/*` notifications; approvals arrive as server requests
//! that wait for a `{ "decision": ... }` reply.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::UserPrompt;
use crate::adapter::{EXITED, drop_queued, fail_prompt, resolve_all, resolve_questions};
use crate::json::{at, id_text, owned, str_at, u64_at, unix_seconds};
use crate::{
    Access, Adapter, AgentSpec, Approval, ApprovalId, Compaction, Decision, FileChange,
    FileChangeKind, Image, Question, QuestionAnswer, QuestionId, QuestionOption, QuestionPrompt,
    Step, ThreadEvent, ToolKind, TurnOutcome, Usage, UsageLimit,
};

/// What a server request that asks the user waits for.
#[derive(Debug)]
enum Asked {
    /// `item/tool/requestUserInput`: the IDs of its questions.
    UserInput(Vec<String>),
    /// `mcpServer/elicitation/request` of a form: its fields.
    Elicitation(Vec<Field>),
}

#[derive(Debug)]
struct PendingQuestion {
    /// The JSON-RPC ID the reply must carry.
    rpc_id: Value,
    asked: Asked,
}

/// Codex's input items of a prompt: its images, then its text.
fn input(prompt: &UserPrompt) -> Vec<Value> {
    let mut input: Vec<Value> = prompt
        .images
        .iter()
        .map(|image| json!({ "type": "image", "url": image.data_url() }))
        .collect();
    if !prompt.text.is_empty() || input.is_empty() {
        input.push(json!({ "type": "text", "text": prompt.text }));
    }
    input
}

/// Codex's collaboration mode: in plan mode each turn asks for Codex's
/// `plan` mode, which proposes a plan and changes nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Default,
    Plan,
}

#[derive(Debug)]
pub struct CodexAdapter {
    cwd: PathBuf,
    model: Option<String>,
    /// Sent with each turn; Codex keeps it for later turns too.
    effort: Option<String>,
    /// Sent with each turn, as the effort is.
    service_tier: Option<String>,
    resume: Option<String>,
    /// The turn to continue from: the thread is forked there instead of
    /// resumed.
    resume_at: Option<String>,
    access: Access,
    mode: Mode,
    /// The model Codex chose when none is set, which the collaboration
    /// mode needs to name.
    default_model: Option<String>,
    next_id: u64,
    initialize_id: Option<u64>,
    thread_request_id: Option<u64>,
    thread: Option<String>,
    /// Set from sending `turn/start` until `turn/completed`.
    in_turn: bool,
    turn_request_id: Option<u64>,
    /// Known from the `turn/start` reply or `turn/started`, whichever is first.
    turn: Option<String>,
    /// An interrupt that came before the turn's ID did.
    pending_interrupt: bool,
    /// Why Codex could not start; every prompt fails with it.
    failed: Option<String>,
    /// Opening the thread failed; the next prompt tries again. Another
    /// Codex may hold the thread for a while (its shared background server
    /// after a terminal's `codex` ended).
    reopen: bool,
    /// Prompts waiting for the thread to open or the running turn to end.
    queued: Vec<UserPrompt>,
    /// Steers waiting for the running turn's ID.
    pending_steers: Vec<UserPrompt>,
    /// Steers sent, by request ID: one Codex refuses runs as a new turn.
    steers: HashMap<u64, UserPrompt>,
    /// Approval ID to the JSON-RPC ID its reply must carry.
    approvals: HashMap<ApprovalId, Value>,
    /// Question ID to what its reply must answer.
    questions: HashMap<QuestionId, PendingQuestion>,
    /// The turn whose compaction was reported: Codex tells of one as an item
    /// and, still, as a deprecated notification.
    compacted: Option<String>,
    /// The latest usage limit state reported, as `(reached, percent / 5,
    /// resets_at)`, so Codex's constant updates are not events.
    limit: Option<(bool, u8, u64)>,
}

impl CodexAdapter {
    pub fn new(spec: &AgentSpec) -> Self {
        Self {
            cwd: spec.cwd.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            service_tier: spec.service_tier.clone(),
            resume: spec.resume.clone(),
            resume_at: spec.resume_at.clone(),
            access: spec.access,
            mode: if spec.plan { Mode::Plan } else { Mode::Default },
            default_model: None,
            next_id: 0,
            initialize_id: None,
            thread_request_id: None,
            thread: None,
            in_turn: false,
            turn_request_id: None,
            turn: None,
            pending_interrupt: false,
            failed: None,
            reopen: false,
            queued: Vec::new(),
            pending_steers: Vec::new(),
            steers: HashMap::new(),
            approvals: HashMap::new(),
            questions: HashMap::new(),
            compacted: None,
            limit: None,
        }
    }

    /// Plan mode's `collaborationMode` is an experimental field, which
    /// Codex takes only from a client that opted in.
    fn initialize_params(&self) -> Value {
        let mut params =
            json!({ "clientInfo": { "name": "atur", "version": env!("CARGO_PKG_VERSION") } });
        if self.mode == Mode::Plan {
            params["capabilities"] = json!({ "experimentalApi": true });
        }
        params
    }

    fn request(&mut self, step: &mut Step, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let mut message = json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method });
        message["params"] = params;
        step.send(message);
        self.next_id
    }

    fn policy(&self) -> (&'static str, &'static str) {
        self.access.codex_policy()
    }

    fn start_thread(&mut self, step: &mut Step) {
        let (approval, sandbox) = self.policy();
        let cwd = self.cwd.to_string_lossy().into_owned();
        let mut params = json!({ "cwd": cwd, "approvalPolicy": approval, "sandbox": sandbox });
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        let id = if let Some(thread) = self.resume.clone() {
            params["threadId"] = json!(thread);
            if let Some(turn) = &self.resume_at {
                // A thread of its own with the turns up to this one, the
                // turns keeping their IDs; the first thread stays as it
                // was. Its ID is reported as `Ready`.
                params["lastTurnId"] = json!(turn);
                self.request(step, "thread/fork", params)
            } else {
                self.request(step, "thread/resume", params)
            }
        } else {
            self.request(step, "thread/start", params)
        };
        self.thread_request_id = Some(id);
    }

    fn start_turn(&mut self, step: &mut Step, prompt: UserPrompt) {
        if let Some(reason) = &self.failed {
            fail_prompt(step, reason);
            return;
        }
        if self.thread.is_none() && self.reopen {
            self.reopen = false;
            self.queued.push(prompt);
            self.start_thread(step);
            return;
        }
        let Some(thread) = self.thread.clone().filter(|_| !self.in_turn) else {
            // Codex refuses a second `turn/start` while a turn runs.
            self.queued.push(prompt);
            return;
        };
        self.in_turn = true;
        self.turn = None;
        step.event(ThreadEvent::TurnStarted);
        let mut params = json!({ "threadId": thread, "input": input(&prompt) });
        if let Some(effort) = &self.effort {
            params["effort"] = json!(effort);
        }
        if let Some(tier) = &self.service_tier {
            params["serviceTier"] = json!(tier);
        }
        if self.mode == Mode::Plan {
            match self.collaboration_mode() {
                Some(mode) => params["collaborationMode"] = mode,
                None => step.event(ThreadEvent::Warning(
                    "Codex did not say which model it uses, so plan mode is off for this turn."
                        .to_owned(),
                )),
            }
        }
        let id = self.request(step, "turn/start", params);
        self.turn_request_id = Some(id);
    }

    /// `turn/start`'s `collaborationMode` (experimental) for plan mode:
    /// `{mode: "plan", settings: {model, reasoning_effort,
    /// developer_instructions: null}}`, where a null `developer_instructions`
    /// means Codex's built-in plan instructions. Checked against the
    /// `codex app-server generate-json-schema --experimental` output of
    /// codex-cli 0.172.0, not against a running Codex.
    fn collaboration_mode(&self) -> Option<Value> {
        let model = self.model.as_ref().or(self.default_model.as_ref())?;
        Some(json!({
            "mode": "plan",
            "settings": {
                "model": model,
                "reasoning_effort": self.effort,
                "developer_instructions": null,
            },
        }))
    }

    fn next_queued(&mut self, step: &mut Step) {
        if !self.queued.is_empty() {
            let prompt = self.queued.remove(0);
            self.start_turn(step, prompt);
        }
    }

    fn turn_known(&mut self, turn: Option<&str>, step: &mut Step) {
        if self.turn.is_none() {
            self.turn = turn.map(str::to_owned);
        }
        if self.turn.is_some() {
            for prompt in std::mem::take(&mut self.pending_steers) {
                self.send_steer(step, prompt);
            }
        }
        if self.pending_interrupt && self.turn.is_some() {
            // The queue was dropped when the user interrupted; prompts sent
            // since then are new and stay.
            self.pending_interrupt = false;
            self.send_interrupt(step);
        }
    }

    fn send_steer(&mut self, step: &mut Step, prompt: UserPrompt) {
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.turn.clone()) else {
            self.pending_steers.push(prompt);
            return;
        };
        let id = self.request(
            step,
            "turn/steer",
            json!({ "threadId": thread, "expectedTurnId": turn, "input": input(&prompt) }),
        );
        self.steers.insert(id, prompt);
    }

    fn send_interrupt(&mut self, step: &mut Step) {
        match (self.thread.clone(), self.turn.clone()) {
            (Some(thread), Some(turn)) => {
                self.request(
                    step,
                    "turn/interrupt",
                    json!({ "threadId": thread, "turnId": turn }),
                );
            }
            // `turn/start` is on its way; interrupt once its ID is known.
            _ => self.pending_interrupt = true,
        }
    }

    fn end_turn(&mut self, outcome: TurnOutcome, step: &mut Step) {
        // Steers the turn never got run next, before the queue.
        let unsent = std::mem::take(&mut self.pending_steers);
        self.queued.splice(0..0, unsent);
        let turn = self.turn.take();
        self.in_turn = false;
        self.turn_request_id = None;
        self.pending_interrupt = false;
        resolve_all(step, &mut self.approvals);
        resolve_questions(step, &mut self.questions);
        if outcome == TurnOutcome::Completed
            && let Some(token) = turn
        {
            step.event(ThreadEvent::Checkpoint { token });
        }
        step.event(ThreadEvent::TurnFinished(outcome));
        self.next_queued(step);
    }

    fn fail(&mut self, reason: String, step: &mut Step) {
        for _ in std::mem::take(&mut self.queued) {
            fail_prompt(step, &reason);
        }
        self.failed = Some(reason);
    }

    fn response(&mut self, message: &Value, step: &mut Step) {
        let id = message.get("id").and_then(Value::as_u64);
        if let Some(prompt) = id.and_then(|id| self.steers.remove(&id)) {
            // The turn ended before Codex read it: it runs as a turn.
            if message.get("error").is_some() {
                self.start_turn(step, prompt);
            }
            return;
        }
        if let Some(error) = message.get("error") {
            let text = owned(error, &["message"]);
            if id.is_some() && id == self.thread_request_id {
                self.thread_request_id = None;
                let reason = format!("Codex could not open the thread: {text}");
                for _ in std::mem::take(&mut self.queued) {
                    fail_prompt(step, &reason);
                }
                self.reopen = true;
            } else if id.is_some() && id == self.initialize_id {
                self.fail(format!("Codex could not open the thread: {text}"), step);
            } else if id.is_some() && id == self.turn_request_id && self.in_turn {
                self.end_turn(TurnOutcome::Failed(text), step);
            } else {
                step.event(ThreadEvent::Warning(text));
            }
            return;
        }
        if id.is_some() && id == self.initialize_id {
            step.send(json!({ "jsonrpc": "2.0", "method": "initialized" }));
            self.start_thread(step);
        } else if id.is_some() && id == self.thread_request_id {
            let Some(thread) = str_at(message, &["result", "thread", "id"]) else {
                self.fail("Codex opened a thread without an ID".to_owned(), step);
                return;
            };
            self.thread = Some(thread.to_owned());
            self.default_model = str_at(message, &["result", "model"]).map(str::to_owned);
            step.event(ThreadEvent::Ready {
                session_id: thread.to_owned(),
            });
            self.next_queued(step);
        } else if id.is_some() && id == self.turn_request_id {
            let turn = str_at(message, &["result", "turn", "id"]).map(str::to_owned);
            self.turn_known(turn.as_deref(), step);
        }
    }

    fn server_request(&mut self, message: &Value, step: &mut Step) {
        let Some(id) = message.get("id").cloned() else {
            return;
        };
        let method = str_at(message, &["method"]).unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let (kind, title) = match method {
            "item/commandExecution/requestApproval" => (ToolKind::Command, command_title(&params)),
            "item/fileChange/requestApproval" => (
                ToolKind::Edit,
                str_at(&params, &["reason"])
                    .unwrap_or("Change files")
                    .to_owned(),
            ),
            "item/tool/requestUserInput" => {
                self.ask_user_input(id, &params, step);
                return;
            }
            "mcpServer/elicitation/request" => {
                self.elicit(id, &params, step);
                return;
            }
            _ => {
                // Client-side tools are not supported yet; an error lets the
                // agent go on instead of waiting forever.
                step.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Atur does not support {method} yet") },
                }));
                return;
            }
        };
        let can_allow_for_session = at(&params, &["availableDecisions"])
            .and_then(Value::as_array)
            .is_none_or(|choices| choices.iter().any(|c| c == "acceptForSession"));
        let approval = ApprovalId(id_text(&id));
        self.approvals.insert(approval.clone(), id);
        step.event(ThreadEvent::ApprovalRequested(Approval {
            id: approval,
            kind,
            title,
            item: str_at(&params, &["itemId"]).map(str::to_owned),
            can_allow_for_session,
        }));
    }

    /// `item/tool/requestUserInput` (`ToolRequestUserInputParams`):
    /// `questions: [{id, header, question, options: [{label, description}]
    /// | null, isOther, isSecret}]`.
    fn ask_user_input(&mut self, rpc_id: Value, params: &Value, step: &mut Step) {
        let list = at(params, &["questions"])
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if list.is_empty() {
            step.send(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": {} } }));
            return;
        }
        let mut ids = Vec::new();
        let mut questions = Vec::new();
        for question in list {
            let options: Vec<QuestionOption> = at(question, &["options"])
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    Some(QuestionOption {
                        label: str_at(option, &["label"])?.to_owned(),
                        description: owned(option, &["description"]),
                    })
                })
                .collect();
            ids.push(owned(question, &["id"]));
            questions.push(Question {
                header: owned(question, &["header"]),
                text: owned(question, &["question"]),
                // Without options only text can answer; `isOther` adds it
                // beside them.
                allow_text: options.is_empty()
                    || question
                        .get("isOther")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                options,
                multi_select: false,
            });
        }
        let id = QuestionId(id_text(&rpc_id));
        step.event(ThreadEvent::QuestionRequested(QuestionPrompt {
            id: id.clone(),
            item: str_at(params, &["itemId"]).map(str::to_owned),
            questions,
        }));
        self.questions.insert(
            id,
            PendingQuestion {
                rpc_id,
                asked: Asked::UserInput(ids),
            },
        );
    }

    /// `mcpServer/elicitation/request` (`McpServerElicitationRequestParams`).
    /// A form (`mode: "form"`) becomes one question per field; the other
    /// modes (a URL to visit, the vendor's own forms) are declined.
    fn elicit(&mut self, rpc_id: Value, params: &Value, step: &mut Step) {
        let message = owned(params, &["message"]);
        let fields = (str_at(params, &["mode"]) == Some("form"))
            .then(|| elicitation_fields(params))
            .filter(|fields| !fields.is_empty());
        let Some(fields) = fields else {
            step.send(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "decline" } }));
            return;
        };
        let questions = fields
            .iter()
            .enumerate()
            .map(|(index, field)| field.question(if index == 0 { &message } else { "" }))
            .collect();
        let id = QuestionId(id_text(&rpc_id));
        step.event(ThreadEvent::QuestionRequested(QuestionPrompt {
            id: id.clone(),
            item: None,
            questions,
        }));
        self.questions.insert(
            id,
            PendingQuestion {
                rpc_id,
                asked: Asked::Elicitation(fields),
            },
        );
    }

    /// Reports a compaction, once per turn. Codex tells whether it ran on its
    /// own only in its logs, so it is never reported as automatic.
    fn compaction(&mut self, params: &Value, step: &mut Step) {
        // One notification may lack the turn ID: it is the running turn's.
        let turn = str_at(params, &["turnId"])
            .map(str::to_owned)
            .or_else(|| self.turn.clone())
            .unwrap_or_default();
        if turn.is_empty() || self.compacted.as_deref() != Some(turn.as_str()) {
            self.compacted = Some(turn);
            step.event(ThreadEvent::Compacted(Compaction::default()));
        }
    }

    fn notification(&mut self, method: &str, params: &Value, step: &mut Step) {
        match method {
            "turn/started" => self.turn_known(str_at(params, &["turn", "id"]), step),
            "serverRequest/resolved" => {
                if let Some(id) = params.get("requestId") {
                    let approval = ApprovalId(id_text(id));
                    if self.approvals.remove(&approval).is_some() {
                        step.event(ThreadEvent::ApprovalResolved(approval));
                    }
                    let question = QuestionId(id_text(id));
                    if self.questions.remove(&question).is_some() {
                        step.event(ThreadEvent::QuestionResolved(question));
                    }
                }
            }
            "turn/completed" if self.in_turn => {
                let outcome = match str_at(params, &["turn", "status"]) {
                    Some("interrupted") => TurnOutcome::Interrupted,
                    Some("failed") => TurnOutcome::Failed(
                        str_at(params, &["turn", "error", "message"])
                            .unwrap_or("Codex stopped with an error")
                            .to_owned(),
                    ),
                    _ => TurnOutcome::Completed,
                };
                self.end_turn(outcome, step);
            }
            "item/agentMessage/delta" => step.event(ThreadEvent::TextDelta {
                item: owned(params, &["itemId"]),
                delta: owned(params, &["delta"]),
            }),
            "item/reasoning/summaryTextDelta" => step.event(ThreadEvent::ReasoningDelta {
                item: owned(params, &["itemId"]),
                delta: owned(params, &["delta"]),
            }),
            "item/commandExecution/outputDelta" => step.event(ThreadEvent::ToolOutput {
                item: owned(params, &["itemId"]),
                delta: owned(params, &["delta"]),
            }),
            "thread/compacted" => self.compaction(params, step),
            "item/completed" if str_at(params, &["item", "type"]) == Some("contextCompaction") => {
                self.compaction(params, step);
            }
            "account/rateLimits/updated" => {
                match rate_limit(params) {
                    Some(limit) => {
                        let state = (limit.reached, limit.used_percent / 5, limit.resets_at);
                        if self.limit != Some(state) {
                            self.limit = Some(state);
                            step.event(ThreadEvent::UsageLimit(limit));
                        }
                    }
                    // Healthy again: a later warning is news.
                    None if rate_limits_known(params) => self.limit = None,
                    None => {}
                }
            }
            "item/started" => item_started(params.get("item").unwrap_or(&Value::Null), step),
            "item/completed" => item_completed(params.get("item").unwrap_or(&Value::Null), step),
            "turn/diff/updated" => step.event(ThreadEvent::TurnDiff {
                diff: owned(params, &["diff"]),
            }),
            // `total` counts the whole thread; `last` is the latest request,
            // whose size is how much of the context window is taken.
            "thread/tokenUsage/updated" => step.event(ThreadEvent::Usage(Usage {
                input_tokens: u64_at(params, &["tokenUsage", "total", "inputTokens"]),
                cached_input_tokens: u64_at(params, &["tokenUsage", "total", "cachedInputTokens"]),
                output_tokens: u64_at(params, &["tokenUsage", "total", "outputTokens"]),
                context_tokens: u64_at(params, &["tokenUsage", "last", "totalTokens"]),
                context_window: u64_at(params, &["tokenUsage", "modelContextWindow"]),
            })),
            "thread/name/updated" => {
                if let Some(name) = str_at(params, &["threadName"]) {
                    step.event(ThreadEvent::Title(name.to_owned()));
                }
            }
            "error" => step.event(ThreadEvent::Warning(owned(params, &["error", "message"]))),
            _ => {}
        }
    }
}

/// Whether an `account/rateLimits/updated` notification carries a window.
fn rate_limits_known(params: &Value) -> bool {
    ["primary", "secondary"]
        .into_iter()
        .any(|name| at(params, &["rateLimits", name]).is_some_and(Value::is_object))
}

/// A JSON number as a float, whether the agent wrote it as an integer or not.
fn number_at(value: &Value, path: &[&str]) -> Option<f64> {
    at(value, path)?
        .as_f64()
        .filter(|number| number.is_finite())
}

/// The usage limit an `account/rateLimits/updated` notification reports, when
/// it is reached or at least 80% used: the fuller of its two windows.
/// Codex has no warning state of its own.
fn rate_limit(params: &Value) -> Option<UsageLimit> {
    let snapshot = at(params, &["rateLimits"])?;
    let percent = |window: &Value| number_at(window, &["usedPercent"]).unwrap_or(0.0);
    let window = ["primary", "secondary"]
        .into_iter()
        .filter_map(|name| snapshot.get(name).filter(|window| window.is_object()))
        .max_by(|a, b| percent(a).total_cmp(&percent(b)))?;
    let fraction = percent(window).clamp(0.0, 100.0);
    let used = (0..=100u8)
        .find(|used| f64::from(*used) + 0.5 > fraction)
        .unwrap_or(100);
    let reached = used >= 100
        || snapshot
            .get("rateLimitReachedType")
            .is_some_and(|reached| !reached.is_null());
    (reached || used >= 80).then(|| UsageLimit {
        reached,
        used_percent: used,
        resets_at: unix_seconds(number_at(window, &["resetsAt"]).unwrap_or(0.0)),
    })
}

/// One field of an MCP elicitation form.
#[derive(Debug)]
struct Field {
    key: String,
    title: String,
    description: String,
    kind: FieldKind,
}

#[derive(Debug)]
enum FieldKind {
    Text,
    Number {
        integer: bool,
    },
    Boolean,
    /// One of the values, shown by their titles.
    Choice(Vec<(String, String)>),
    /// Several of the values, shown by their titles.
    Choices(Vec<(String, String)>),
}

/// The fields of a form's `requestedSchema.properties`, sorted by key.
///
/// Sorted here rather than left to the map: whether `serde_json` keeps the
/// schema's order depends on its `preserve_order` feature, which other crates
/// in a build can switch on.
fn elicitation_fields(params: &Value) -> Vec<Field> {
    let Some(properties) =
        at(params, &["requestedSchema", "properties"]).and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut properties: Vec<_> = properties.iter().collect();
    properties.sort_unstable_by_key(|(key, _)| *key);
    properties
        .into_iter()
        .map(|(key, schema)| {
            let kind = match str_at(schema, &["type"]) {
                Some("boolean") => FieldKind::Boolean,
                Some("number") => FieldKind::Number { integer: false },
                Some("integer") => FieldKind::Number { integer: true },
                Some("array") => FieldKind::Choices(
                    enum_values(
                        at(schema, &["items"]).unwrap_or(&Value::Null),
                        "anyOf",
                        None,
                    )
                    .unwrap_or_default(),
                ),
                _ => enum_values(schema, "oneOf", Some("enumNames"))
                    .map_or(FieldKind::Text, FieldKind::Choice),
            };
            Field {
                key: key.clone(),
                title: str_at(schema, &["title"]).unwrap_or(key).to_owned(),
                description: owned(schema, &["description"]),
                kind,
            }
        })
        .collect()
}

/// The `(value, title)` pairs of an enum schema: `enum` (titled by
/// `names` when it has them), or `titled`'s `{const, title}` list.
fn enum_values(schema: &Value, titled: &str, names: Option<&str>) -> Option<Vec<(String, String)>> {
    if let Some(list) = at(schema, &[titled]).and_then(Value::as_array) {
        return Some(
            list.iter()
                .filter_map(|option| {
                    let value = str_at(option, &["const"])?;
                    Some((
                        value.to_owned(),
                        str_at(option, &["title"]).unwrap_or(value).to_owned(),
                    ))
                })
                .collect(),
        );
    }
    let values = at(schema, &["enum"])?.as_array()?;
    let names = names.and_then(|names| at(schema, &[names])?.as_array());
    Some(
        values
            .iter()
            .enumerate()
            .filter_map(|(index, value)| {
                let value = value.as_str()?;
                let title = names
                    .and_then(|names| names.get(index)?.as_str())
                    .unwrap_or(value);
                Some((value.to_owned(), title.to_owned()))
            })
            .collect(),
    )
}

impl Field {
    /// The form's `message` goes with its first field.
    fn question(&self, message: &str) -> Question {
        let text = [message, &self.description]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let option = |label: &str| QuestionOption {
            label: label.to_owned(),
            description: String::new(),
        };
        let (options, multi_select) = match &self.kind {
            FieldKind::Boolean => (vec![option("Yes"), option("No")], false),
            FieldKind::Choice(values) => (
                values.iter().map(|(_, title)| option(title)).collect(),
                false,
            ),
            FieldKind::Choices(values) => (
                values.iter().map(|(_, title)| option(title)).collect(),
                true,
            ),
            FieldKind::Text | FieldKind::Number { .. } => (Vec::new(), false),
        };
        Question {
            header: self.title.clone(),
            text: if text.is_empty() {
                self.title.clone()
            } else {
                text
            },
            allow_text: options.is_empty(),
            options,
            multi_select,
        }
    }

    /// What the form takes for the user's answer; `None` leaves the field
    /// out.
    fn value(&self, answer: &QuestionAnswer) -> Option<Value> {
        let text = answer.parts().join(", ");
        if text.is_empty() {
            return None;
        }
        match &self.kind {
            FieldKind::Text => Some(Value::String(text)),
            FieldKind::Number { integer: true } => text.parse::<i64>().ok().map(Value::from),
            FieldKind::Number { integer: false } => text
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number),
            FieldKind::Boolean => Some(Value::Bool(matches!(
                text.to_lowercase().as_str(),
                "yes" | "true"
            ))),
            FieldKind::Choice(values) => Some(Value::String(
                values
                    .iter()
                    .find(|(_, title)| *title == text)
                    .map_or(text, |(value, _)| value.clone()),
            )),
            FieldKind::Choices(values) => Some(Value::Array(
                answer
                    .parts()
                    .into_iter()
                    .map(|part| {
                        let value = values.iter().find(|(_, title)| title == part);
                        Value::String(value.map_or(part, |(value, _)| value.as_str()).to_owned())
                    })
                    .collect(),
            )),
        }
    }
}

/// The reply to an elicitation: `{action, content}` where `content` maps
/// each field's key to its value.
fn elicitation_reply(fields: &[Field], answers: Option<&[QuestionAnswer]>) -> Value {
    let Some(answers) = answers else {
        return json!({ "action": "decline" });
    };
    let content: serde_json::Map<String, Value> = fields
        .iter()
        .zip(answers)
        .filter_map(|(field, answer)| Some((field.key.clone(), field.value(answer)?)))
        .collect();
    json!({ "action": "accept", "content": content })
}

/// The reply to `item/tool/requestUserInput`: `{answers: {<question id>:
/// {answers: [..]}}}`. Declined is an error, which fails the tool call and
/// lets the agent go on.
fn user_input_reply(rpc_id: &Value, ids: &[String], answers: Option<&[QuestionAnswer]>) -> Value {
    let Some(answers) = answers else {
        return json!({
            "jsonrpc": "2.0", "id": rpc_id,
            "error": { "code": -32000, "message": "The user declined to answer." },
        });
    };
    let answers: serde_json::Map<String, Value> = ids
        .iter()
        .zip(answers)
        .map(|(id, answer)| (id.clone(), json!({ "answers": answer.parts() })))
        .collect();
    json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": answers } })
}

/// The command a user would recognise: the parsed actions, without the
/// `zsh -lc "..."` wrapper Codex runs them in.
fn command_title(value: &Value) -> String {
    let actions: Vec<&str> = at(value, &["commandActions"])
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| str_at(a, &["command"]))
                .collect()
        })
        .unwrap_or_default();
    if actions.is_empty() {
        owned(value, &["command"])
    } else {
        actions.join(" && ")
    }
}

fn changes(item: &Value) -> Vec<FileChange> {
    at(item, &["changes"])
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|change| FileChange {
                    path: owned(change, &["path"]),
                    kind: match str_at(change, &["kind", "type"]) {
                        Some("add") => FileChangeKind::Add,
                        Some("delete") => FileChangeKind::Delete,
                        _ => FileChangeKind::Update,
                    },
                    diff: str_at(change, &["diff"]).map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn file_names(item: &Value) -> String {
    changes(item)
        .iter()
        .map(|c| c.path.rsplit('/').next().unwrap_or(&c.path).to_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn item_started(item: &Value, step: &mut Step) {
    let id = owned(item, &["id"]);
    let (kind, title) = match str_at(item, &["type"]) {
        Some("commandExecution") => (ToolKind::Command, command_title(item)),
        Some("fileChange") => (ToolKind::Edit, file_names(item)),
        Some("mcpToolCall") => (
            ToolKind::Mcp,
            format!("{}.{}", owned(item, &["server"]), owned(item, &["tool"])),
        ),
        Some("webSearch") => (ToolKind::Search, owned(item, &["query"])),
        _ => return,
    };
    step.event(ThreadEvent::ToolStarted {
        item: id,
        kind,
        title,
        parent: None,
    });
}

fn item_completed(item: &Value, step: &mut Step) {
    let id = owned(item, &["id"]);
    let ok = str_at(item, &["status"]).is_none_or(|s| s == "completed");
    match str_at(item, &["type"]) {
        Some("agentMessage") => step.event(ThreadEvent::Text {
            item: id,
            text: owned(item, &["text"]),
        }),
        // The completed item is the whole plan; its deltas are not used.
        Some("plan") => step.event(ThreadEvent::PlanProposed {
            item: id,
            text: owned(item, &["text"]),
        }),
        Some("commandExecution") => step.event(ThreadEvent::ToolFinished {
            item: id,
            ok: ok
                && at(item, &["exitCode"])
                    .and_then(Value::as_i64)
                    .is_none_or(|c| c == 0),
            output: str_at(item, &["aggregatedOutput"]).map(str::to_owned),
        }),
        Some("fileChange") => {
            step.event(ThreadEvent::FilesChanged {
                item: id.clone(),
                changes: changes(item),
            });
            step.event(ThreadEvent::ToolFinished {
                item: id,
                ok,
                output: None,
            });
        }
        Some("mcpToolCall") => {
            for block in at(item, &["result", "content"])
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(image) = crate::image::mcp_block(&id, block) {
                    step.event(image);
                }
            }
            step.event(ThreadEvent::ToolFinished {
                item: id,
                ok,
                output: None,
            });
        }
        Some("imageView") => {
            if let Some(path) = str_at(item, &["path"]).filter(|p| !p.is_empty()) {
                step.event(ThreadEvent::Image {
                    item: id,
                    image: Image::File {
                        path: path.to_owned(),
                    },
                });
            }
        }
        Some("webSearch") => {
            step.event(ThreadEvent::ToolFinished {
                item: id,
                ok,
                output: None,
            });
        }
        _ => {}
    }
}

impl Adapter for CodexAdapter {
    fn start(&mut self) -> Step {
        let mut step = Step::default();
        let id = self.request(&mut step, "initialize", self.initialize_params());
        self.initialize_id = Some(id);
        step
    }

    fn receive(&mut self, message: Value) -> Step {
        let mut step = Step::default();
        let has_id = message.get("id").is_some();
        match str_at(&message, &["method"]) {
            Some(_) if has_id => self.server_request(&message, &mut step),
            Some(method) => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                self.notification(method, &params, &mut step);
            }
            None if has_id => self.response(&message, &mut step),
            None => {}
        }
        step
    }

    fn submit(&mut self, prompt: UserPrompt) -> Step {
        let mut step = Step::default();
        self.start_turn(&mut step, prompt);
        step
    }

    fn steer(&mut self, prompt: UserPrompt) -> Step {
        let mut step = Step::default();
        if self.in_turn && self.failed.is_none() {
            self.send_steer(&mut step, prompt);
        } else {
            self.start_turn(&mut step, prompt);
        }
        step
    }

    fn interrupt(&mut self) -> Step {
        let mut step = Step::default();
        if !self.in_turn {
            return step;
        }
        drop_queued(&mut step, &mut self.pending_steers);
        drop_queued(&mut step, &mut self.queued);
        self.send_interrupt(&mut step);
        step
    }

    fn answer(&mut self, approval: &ApprovalId, decision: Decision) -> Step {
        let mut step = Step::default();
        if let Some(id) = self.approvals.remove(approval) {
            let decision = match decision {
                Decision::Allow => "accept",
                Decision::AllowForSession => "acceptForSession",
                Decision::Deny => "decline",
                Decision::DenyAndStop => {
                    // Codex ends the turn itself on `cancel`.
                    drop_queued(&mut step, &mut self.queued);
                    "cancel"
                }
            };
            step.send(json!({ "jsonrpc": "2.0", "id": id, "result": { "decision": decision } }));
        }
        step
    }

    fn answer_question(
        &mut self,
        question: &QuestionId,
        answers: Option<Vec<QuestionAnswer>>,
    ) -> Step {
        let mut step = Step::default();
        let Some(pending) = self.questions.remove(question) else {
            return step;
        };
        let answers = answers.as_deref();
        step.send(match &pending.asked {
            Asked::UserInput(ids) => user_input_reply(&pending.rpc_id, ids, answers),
            Asked::Elicitation(fields) => json!({
                "jsonrpc": "2.0", "id": pending.rpc_id,
                "result": elicitation_reply(fields, answers),
            }),
        });
        step
    }

    fn closed(&mut self) -> Step {
        let mut step = Step::default();
        resolve_questions(&mut step, &mut self.questions);
        if self.in_turn {
            self.in_turn = false;
            resolve_all(&mut step, &mut self.approvals);
            step.event(ThreadEvent::TurnFinished(TurnOutcome::Failed(
                EXITED.to_owned(),
            )));
        }
        // Steers waiting for the turn's ID end as prompts that couldn't run.
        for _ in std::mem::take(&mut self.pending_steers) {
            fail_prompt(&mut step, EXITED);
        }
        self.steers.clear();
        self.fail(EXITED.to_owned(), &mut step);
        step
    }
}
