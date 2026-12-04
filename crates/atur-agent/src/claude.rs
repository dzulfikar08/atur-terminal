//! Claude Code through the protocol the Claude Agent SDK speaks to the
//! `claude` CLI: `-p --input-format stream-json --output-format stream-json
//! --permission-prompt-tool stdio`.
//!
//! The CLI prints one JSON object per line: `system` (`init` carries the
//! session ID), `stream_event` (partial message deltas), `assistant` and `user`
//! messages (tool calls and their results), `result` (end of a turn), and
//! `control_request`s that wait for a `control_response`. Permission prompts
//! are `control_request`s of subtype `can_use_tool`. Prompts are written as
//! `user` messages and may be sent at any time.
//!
//! The protocol is not formally documented; the transcript tests pin the
//! shape this adapter was written against.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::UserPrompt;
use crate::adapter::{EXITED, drop_queued, fail_prompt, resolve_all, resolve_questions};
use crate::json::{at, owned, str_at, u64_at, unix_seconds};
use crate::{
    Adapter, Approval, ApprovalId, Compaction, Decision, FileChange, FileChangeKind, Question,
    QuestionAnswer, QuestionId, QuestionOption, QuestionPrompt, Step, ThreadEvent, ToolKind,
    TurnOutcome, Usage, UsageLimit,
};

#[derive(Debug)]
struct PendingApproval {
    request_id: String,
    input: Value,
    suggestions: Value,
}

/// An `AskUserQuestion` tool call waiting for its answers.
#[derive(Debug)]
struct PendingQuestion {
    request_id: String,
    input: Value,
    /// The question texts, which key the answers.
    questions: Vec<String>,
}

#[derive(Debug)]
struct ToolCall {
    kind: ToolKind,
    path: Option<String>,
}

#[derive(Debug, Default)]
pub struct ClaudeAdapter {
    next_request: u64,
    session: Option<String>,
    in_turn: bool,
    /// Prompts sent while a turn runs wait for it, so that each prompt is
    /// one turn with one `TurnStarted` and one `TurnFinished`.
    queued: Vec<UserPrompt>,
    /// Set once the CLI exited; every prompt fails with it.
    failed: Option<String>,
    interrupting: bool,
    /// Counts the messages written, which the CLI echoes by their UUID
    /// once it read them (`--replay-user-messages`).
    next_message: u64,
    /// Steers written during a turn that the CLI hasn't read yet.
    unread_steers: Vec<String>,
    /// A turn ended before the CLI read its steers: it runs them as a turn
    /// of its own next, and prompts wait for that turn.
    steer_turn: bool,
    /// The message the stream deltas currently belong to.
    streaming_message: Option<String>,
    approvals: HashMap<ApprovalId, PendingApproval>,
    questions: HashMap<QuestionId, PendingQuestion>,
    tools: HashMap<String, ToolCall>,
    /// `ExitPlanMode` calls, by tool call: the plan is shown as a proposed
    /// plan, not as a tool call, and only once, whichever of the call and its
    /// permission request comes first.
    plans: std::collections::HashSet<String>,
    /// The model the CLI reported when it started, or the one asked for.
    model: Option<String>,
    /// The context window the latest result reported, which is the
    /// model's real one.
    window: Option<u64>,
    /// The latest top-level assistant message of the running turn, by the
    /// `uuid` of its record, and whether it ends in a tool call. A turn that
    /// ends on a message without one can be continued from there.
    last_message: Option<(String, bool)>,
    /// The tokens in context after the latest assistant message.
    context: u64,
    /// The model of the latest top-level assistant message.
    message_model: Option<String>,
    /// The latest usage limit state reported, so a repeat is not news.
    limit: Option<UsageLimit>,
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// An adapter for a spec's model, whose ID says how big its context is
    /// before the first turn reports it.
    pub fn for_spec(spec: &crate::AgentSpec) -> Self {
        Self {
            model: spec.model.clone(),
            ..Self::default()
        }
    }

    fn context_window(&self) -> u64 {
        self.window
            .unwrap_or_else(|| crate::claude_context_window(self.model.as_deref()))
    }

    /// The tokens a message's `usage` holds in the model's context: its
    /// whole input, cached or not, and what it wrote. Unlike a result's,
    /// a message's usage is of one request, so it is the context's size.
    fn context_usage(&mut self, usage: &Value, step: &mut Step) {
        let input = u64_at(usage, &["input_tokens"]);
        let cache_write = u64_at(usage, &["cache_creation_input_tokens"]);
        let cache_read = u64_at(usage, &["cache_read_input_tokens"]);
        let output = u64_at(usage, &["output_tokens"]);
        let context = input + cache_write + cache_read + output;
        if context == 0 || context == self.context {
            return;
        }
        self.context = context;
        step.event(ThreadEvent::Usage(Usage {
            input_tokens: input + cache_write + cache_read,
            cached_input_tokens: cache_read,
            output_tokens: output,
            context_tokens: context,
            context_window: self.context_window(),
        }));
    }

    /// Reports a plan once per `ExitPlanMode` call.
    fn propose(&mut self, call: &str, plan: String, step: &mut Step) {
        if self.plans.insert(call.to_owned()) {
            step.event(ThreadEvent::PlanProposed {
                item: call.to_owned(),
                text: plan,
            });
        }
    }

    fn control_request(&mut self, step: &mut Step, request: Value) {
        self.next_request += 1;
        let mut message = json!({
            "type": "control_request",
            "request_id": format!("atur-{}", self.next_request),
        });
        message["request"] = request;
        step.send(message);
    }

    fn stream_event(&mut self, event: &Value, step: &mut Step) {
        match str_at(event, &["type"]) {
            Some("message_start") => {
                self.streaming_message = str_at(event, &["message", "id"]).map(str::to_owned);
            }
            Some("content_block_delta") => {
                let Some(message) = &self.streaming_message else {
                    return;
                };
                let item = format!("{message}:{}", u64_at(event, &["index"]));
                match str_at(event, &["delta", "type"]) {
                    Some("text_delta") => step.event(ThreadEvent::TextDelta {
                        item,
                        delta: owned(event, &["delta", "text"]),
                    }),
                    Some("thinking_delta") => step.event(ThreadEvent::ReasoningDelta {
                        item,
                        delta: owned(event, &["delta", "thinking"]),
                    }),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// An assistant message. `parent` is the subagent tool call it belongs
    /// to, when a subagent wrote it: only its tool calls are shown, under
    /// that call, and its usage and model stay out of the context meter.
    fn assistant(&mut self, message: &Value, parent: Option<&str>, step: &mut Step) {
        let id = owned(message, &["id"]);
        if parent.is_none() {
            if let Some(model) = str_at(message, &["model"]) {
                self.message_model = Some(model.to_owned());
            }
            if let Some(usage) = message.get("usage") {
                self.context_usage(usage, step);
            }
        }
        let Some(blocks) = at(message, &["content"]).and_then(Value::as_array) else {
            return;
        };
        for (index, block) in blocks.iter().enumerate() {
            match str_at(block, &["type"]) {
                Some("text") if parent.is_none() => step.event(ThreadEvent::Text {
                    item: format!("{id}:{index}"),
                    text: owned(block, &["text"]),
                }),
                Some("tool_use") => {
                    let tool = owned(block, &["id"]);
                    let name = str_at(block, &["name"]).unwrap_or_default();
                    let input = block.get("input").unwrap_or(&Value::Null);
                    if name == EXIT_PLAN_MODE
                        && parent.is_none()
                        && let Some(plan) = plan_text(input)
                    {
                        self.propose(&tool, plan, step);
                        continue;
                    }
                    let kind = tool_kind(name);
                    self.tools.insert(
                        tool.clone(),
                        ToolCall {
                            kind,
                            path: edited_path(input),
                        },
                    );
                    step.event(ThreadEvent::ToolStarted {
                        item: tool,
                        kind,
                        title: tool_title(name, input),
                        parent: parent.map(str::to_owned),
                    });
                }
                _ => {}
            }
        }
    }

    fn tool_results(&mut self, message: &Value, record: &Value, step: &mut Step) {
        let Some(blocks) = at(message, &["content"]).and_then(Value::as_array) else {
            return;
        };
        for block in blocks
            .iter()
            .filter(|b| str_at(b, &["type"]) == Some("tool_result"))
        {
            let item = owned(block, &["tool_use_id"]);
            // The plan's own card says it; the denied call is not news.
            if self.plans.contains(&item) {
                continue;
            }
            let ok = !block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(call) = self.tools.remove(&item)
                && ok
                && call.kind == ToolKind::Edit
                && let Some(path) = call.path
            {
                let result = record.get("tool_use_result").unwrap_or(&Value::Null);
                let created = str_at(result, &["type"]) == Some("create");
                let kind = if created {
                    FileChangeKind::Add
                } else {
                    FileChangeKind::Update
                };
                let diff = if created {
                    str_at(result, &["content"]).map(|content| crate::diff::created(&path, content))
                } else {
                    at(result, &["structuredPatch"])
                        .and_then(|patch| crate::diff::patched(&path, patch))
                };
                step.event(ThreadEvent::FilesChanged {
                    item: item.clone(),
                    changes: vec![FileChange { path, kind, diff }],
                });
            }
            for image in block
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| str_at(part, &["type"]) == Some("image"))
            {
                step.event(image_event(&item, image));
            }
            step.event(ThreadEvent::ToolFinished {
                item,
                ok,
                output: result_text(block.get("content")),
            });
        }
    }

    fn result(&mut self, record: &Value, step: &mut Step) {
        // `modelUsage` is keyed by model: the session's own, besides the
        // ones its subagents ran.
        let models = at(record, &["modelUsage"]).and_then(Value::as_object);
        // Without the session's own model there, the model that answered
        // last is the best guess, else the largest window: a subagent's
        // smaller model must not set the meter.
        let window = models
            .and_then(|models| {
                let keyed =
                    |model: &Option<String>| model.as_deref().and_then(|model| models.get(model));
                keyed(&self.model)
                    .or_else(|| keyed(&self.message_model))
                    .or_else(|| {
                        models
                            .values()
                            .max_by_key(|usage| u64_at(usage, &["contextWindow"]))
                    })
            })
            .map(|usage| u64_at(usage, &["contextWindow"]))
            .filter(|window| *window > 0);
        if window.is_some() {
            self.window = window;
        }
        let input = u64_at(record, &["usage", "input_tokens"]);
        let cache_write = u64_at(record, &["usage", "cache_creation_input_tokens"]);
        let cache_read = u64_at(record, &["usage", "cache_read_input_tokens"]);
        step.event(ThreadEvent::Usage(Usage {
            input_tokens: input + cache_write + cache_read,
            cached_input_tokens: cache_read,
            output_tokens: u64_at(record, &["usage", "output_tokens"]),
            context_tokens: self.context,
            context_window: self.context_window(),
        }));
        if !self.in_turn {
            // A result without a prompt of ours, such as a replayed one.
            return;
        }
        let failed = record
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || str_at(record, &["subtype"]).is_some_and(|s| s != "success");
        let outcome = if self.interrupting {
            TurnOutcome::Interrupted
        } else if failed {
            TurnOutcome::Failed(
                str_at(record, &["result"])
                    .or_else(|| str_at(record, &["subtype"]))
                    .unwrap_or("Claude Code stopped with an error")
                    .to_owned(),
            )
        } else {
            TurnOutcome::Completed
        };
        self.in_turn = false;
        self.interrupting = false;
        self.steer_turn = !self.unread_steers.is_empty();
        resolve_all(step, &mut self.approvals);
        resolve_questions(step, &mut self.questions);
        // Only a turn that ended on a message of its own: a cut after a tool
        // call would leave the call without its result.
        let last = self.last_message.take();
        if outcome == TurnOutcome::Completed
            && let Some((token, false)) = last
        {
            step.event(ThreadEvent::Checkpoint { token });
        }
        step.event(ThreadEvent::TurnFinished(outcome));
        if !self.steer_turn && !self.queued.is_empty() {
            let prompt = self.queued.remove(0);
            self.send_prompt(step, prompt);
        }
    }

    fn send_prompt(&mut self, step: &mut Step, prompt: UserPrompt) {
        if let Some(reason) = &self.failed {
            fail_prompt(step, reason);
            return;
        }
        if self.in_turn || self.steer_turn {
            self.queued.push(prompt);
            return;
        }
        self.in_turn = true;
        step.event(ThreadEvent::TurnStarted);
        let (message, _) = self.user_message(&prompt);
        step.send(message);
    }

    /// The CLI's input message of a prompt, and the UUID it echoes it by.
    fn user_message(&mut self, prompt: &UserPrompt) -> (Value, String) {
        self.next_message += 1;
        let uuid = format!("00000000-0000-4000-8000-{:012x}", self.next_message);
        let content = if prompt.images.is_empty() {
            json!(prompt.text)
        } else {
            let mut blocks: Vec<Value> = prompt
                .images
                .iter()
                .map(|image| {
                    json!({ "type": "image", "source": {
                        "type": "base64", "media_type": image.media_type, "data": image.base64(),
                    } })
                })
                .collect();
            if !prompt.text.is_empty() {
                blocks.push(json!({ "type": "text", "text": prompt.text }));
            }
            Value::Array(blocks)
        };
        let message = json!({
            "type": "user",
            "uuid": uuid,
            "message": { "role": "user", "content": content },
            "parent_tool_use_id": null,
            "session_id": self.session.clone().unwrap_or_default(),
        });
        (message, uuid)
    }

    /// The CLI runs a steer that came too late for its turn as a turn of
    /// its own: it echoes it, or its output arrives, while no turn runs.
    fn steered_turn(&mut self, step: &mut Step) {
        if !self.in_turn && self.steer_turn {
            self.steer_turn = false;
            self.in_turn = true;
            step.event(ThreadEvent::TurnStarted);
        }
    }

    /// The CLI read a message of ours.
    fn echoed(&mut self, record: &Value, step: &mut Step) {
        let Some(uuid) = str_at(record, &["uuid"]) else {
            return;
        };
        if let Some(position) = self.unread_steers.iter().position(|unread| unread == uuid) {
            self.unread_steers.remove(position);
            self.steered_turn(step);
        }
    }

    fn control(&mut self, record: &Value, step: &mut Step) {
        let request_id = owned(record, &["request_id"]);
        let request = record.get("request").unwrap_or(&Value::Null);
        if str_at(request, &["subtype"]) != Some("can_use_tool") {
            let subtype = str_at(request, &["subtype"]).unwrap_or("unknown");
            step.send(json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": request_id,
                    "error": format!("Atur does not support {subtype} yet"),
                },
            }));
            return;
        }
        let name = str_at(request, &["tool_name"]).unwrap_or_default();
        let input = request.get("input").cloned().unwrap_or(Value::Null);
        if name == EXIT_PLAN_MODE
            && let Some(plan) = plan_text(&input)
        {
            // The plan is for the user to review, not for Claude to start
            // on: deny the tool, which keeps the CLI in plan mode and lets
            // the turn end. The app's Implement turns plan mode off.
            let call = str_at(request, &["tool_use_id"])
                .unwrap_or(&request_id)
                .to_owned();
            self.propose(&call, plan, step);
            step.send(json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": {
                        "behavior": "deny",
                        "message": "The user will review the plan. Stop here and wait for their answer; do not start on it.",
                    },
                },
            }));
            return;
        }
        if name == ASK_USER_QUESTION
            && let Some(questions) = ask_user_questions(&input)
        {
            let id = QuestionId(request_id.clone());
            step.event(ThreadEvent::QuestionRequested(QuestionPrompt {
                id: id.clone(),
                item: str_at(request, &["tool_use_id"]).map(str::to_owned),
                questions: questions.clone(),
            }));
            self.questions.insert(
                id,
                PendingQuestion {
                    request_id,
                    input,
                    questions: questions.into_iter().map(|q| q.text).collect(),
                },
            );
            return;
        }
        let suggestions = request
            .get("permission_suggestions")
            .cloned()
            .unwrap_or(Value::Null);
        let id = ApprovalId(request_id.clone());
        step.event(ThreadEvent::ApprovalRequested(Approval {
            id: id.clone(),
            kind: tool_kind(name),
            title: tool_title(name, &input),
            item: str_at(request, &["tool_use_id"]).map(str::to_owned),
            can_allow_for_session: suggestions.as_array().is_some_and(|s| !s.is_empty()),
        }));
        self.approvals.insert(
            id,
            PendingApproval {
                request_id,
                input,
                suggestions,
            },
        );
    }
}

/// The usage limit a `rate_limit_event` reports, when it is near or reached.
///
/// The shape is the Agent SDK's `SDKRateLimitEvent`:
/// `{"type":"rate_limit_event","rate_limit_info":{"status":"allowed" |
/// "allowed_warning" | "rejected","resetsAt":<Unix seconds>,
/// "rateLimitType":"five_hour" | "seven_day" | ..,"utilization":<0..1>}}`.
/// No recorded transcript has one, so the shape is unverified.
fn rate_limit(record: &Value) -> Option<UsageLimit> {
    let info = record.get("rate_limit_info")?;
    let reached = match str_at(info, &["status"])? {
        "rejected" => true,
        "allowed_warning" => false,
        _ => return None,
    };
    let used = at(info, &["utilization"])
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Some(UsageLimit {
        reached,
        // `used` is a fraction of the limit.
        used_percent: (0..=100u8)
            .find(|percent| f64::from(*percent) + 0.5 > used * 100.0)
            .unwrap_or(100),
        resets_at: unix_seconds(
            at(info, &["resetsAt"])
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        ),
    })
}

/// Claude Code's tool that ends plan mode, with `{plan}` in Markdown.
const EXIT_PLAN_MODE: &str = "ExitPlanMode";

/// The plan of an `ExitPlanMode` input, `{plan: "<markdown>"}`; `None`
/// when blank, so the call stays an ordinary approval.
fn plan_text(input: &Value) -> Option<String> {
    str_at(input, &["plan"])
        .filter(|plan| !plan.trim().is_empty())
        .map(str::to_owned)
}

/// Claude Code's tool that asks the user questions.
const ASK_USER_QUESTION: &str = "AskUserQuestion";

/// The questions of an `AskUserQuestion` input:
/// `{questions: [{question, header, options: [{label, description}],
/// multiSelect}]}`. `None` when there is none to ask, or two share a text
/// (the answers are keyed by it, so one would be lost), so the call is an
/// ordinary approval.
fn ask_user_questions(input: &Value) -> Option<Vec<Question>> {
    let questions: Vec<Question> = at(input, &["questions"])?
        .as_array()?
        .iter()
        .filter_map(|question| {
            let text = str_at(question, &["question"])?;
            Some(Question {
                header: owned(question, &["header"]),
                text: text.to_owned(),
                options: at(question, &["options"])
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        Some(QuestionOption {
                            label: str_at(option, &["label"])?.to_owned(),
                            description: owned(option, &["description"]),
                        })
                    })
                    .collect(),
                multi_select: question
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                // Claude Code always offers an "Other" answer of free text.
                allow_text: true,
            })
        })
        .collect();
    let texts: std::collections::HashSet<&str> = questions
        .iter()
        .map(|question| question.text.as_str())
        .collect();
    (!questions.is_empty() && texts.len() == questions.len()).then_some(questions)
}

fn tool_kind(name: &str) -> ToolKind {
    match name {
        "Bash" | "BashOutput" | "KillShell" => ToolKind::Command,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolKind::Edit,
        "Read" => ToolKind::Read,
        "Glob" | "Grep" | "ToolSearch" => ToolKind::Search,
        "WebFetch" | "WebSearch" => ToolKind::Fetch,
        _ if is_subagent_tool(name) => ToolKind::Subagent,
        _ if name.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    }
}

/// The tools that run a subagent: `Task`, called `Agent` by newer CLIs. Their
/// input is `{description, subagent_type, prompt}`.
fn is_subagent_tool(name: &str) -> bool {
    matches!(name, "Task" | "Agent")
}

/// What a subagent call is titled: its short description, else its type.
fn subagent_title(input: &Value) -> Option<String> {
    str_at(input, &["description"])
        .or_else(|| str_at(input, &["subagent_type"]))
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
}

fn edited_path(input: &Value) -> Option<String> {
    str_at(input, &["file_path"])
        .or_else(|| str_at(input, &["notebook_path"]))
        .map(str::to_owned)
}

fn tool_title(name: &str, input: &Value) -> String {
    let file = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
    let found = match name {
        "Bash" => str_at(input, &["command"]).map(str::to_owned),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Read" => {
            edited_path(input).map(|p| file(&p))
        }
        "Glob" | "Grep" => str_at(input, &["pattern"]).map(str::to_owned),
        "WebFetch" => str_at(input, &["url"]).map(str::to_owned),
        "WebSearch" => str_at(input, &["query"]).map(str::to_owned),
        _ if is_subagent_tool(name) => subagent_title(input),
        _ => None,
    };
    found.unwrap_or_else(|| name.to_owned())
}

/// A tool result's image block: `{type: "image", source: {type: "base64",
/// media_type, data}}`.
fn image_event(item: &str, block: &Value) -> ThreadEvent {
    if str_at(block, &["source", "type"]) != Some("base64") {
        return ThreadEvent::Warning("The agent showed an image Atur can't read.".to_owned());
    }
    crate::image::event(
        item,
        str_at(block, &["source", "media_type"]),
        str_at(block, &["source", "data"]),
    )
}

/// A tool result's content as text: a string, or the text parts of a list.
fn result_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| str_at(p, &["text"]))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// What `AskUserQuestion` takes back as `answers`: the question's text to
/// the answer, several choices joined with ", ". A question left blank is
/// left out.
fn question_answers(questions: &[String], answers: &[QuestionAnswer]) -> Value {
    let mut map = serde_json::Map::new();
    for (question, answer) in questions.iter().zip(answers) {
        let parts = answer.parts();
        if !parts.is_empty() {
            map.insert(question.clone(), Value::String(parts.join(", ")));
        }
    }
    Value::Object(map)
}

impl Adapter for ClaudeAdapter {
    fn start(&mut self) -> Step {
        let mut step = Step::default();
        self.control_request(&mut step, json!({ "subtype": "initialize" }));
        step
    }

    fn receive(&mut self, record: Value) -> Step {
        let mut step = Step::default();
        // A subagent's messages carry the tool call that started it. Only
        // its tool calls and their results are shown, under that call.
        let parent = str_at(&record, &["parent_tool_use_id"]).map(str::to_owned);
        let top_level = parent.is_none();
        match str_at(&record, &["type"]) {
            Some("system") if str_at(&record, &["subtype"]) == Some("init") => {
                if let Some(model) = str_at(&record, &["model"]) {
                    self.model = Some(model.to_owned());
                }
                let session = owned(&record, &["session_id"]);
                if self.session.as_deref() != Some(session.as_str()) {
                    self.session = Some(session.clone());
                    step.event(ThreadEvent::Ready {
                        session_id: session,
                    });
                }
            }
            Some("stream_event") if top_level => {
                self.steered_turn(&mut step);
                if let Some(event) = record.get("event") {
                    self.stream_event(event, &mut step);
                }
            }
            Some("assistant") => {
                self.steered_turn(&mut step);
                if top_level && let Some(uuid) = str_at(&record, &["uuid"]) {
                    let ends_in_tool = at(&record, &["message", "content"])
                        .and_then(Value::as_array)
                        .and_then(|blocks| blocks.last())
                        .is_none_or(|block| str_at(block, &["type"]) == Some("tool_use"));
                    self.last_message = Some((uuid.to_owned(), ends_in_tool));
                }
                if let Some(message) = record.get("message") {
                    self.assistant(message, parent.as_deref(), &mut step);
                }
            }
            // `--replay-user-messages`: the CLI read one of ours.
            Some("user") if record.get("isReplay").and_then(Value::as_bool) == Some(true) => {
                self.echoed(&record, &mut step);
            }
            Some("user") => {
                if let Some(message) = record.get("message") {
                    self.tool_results(message, &record, &mut step);
                }
            }
            Some("system") if str_at(&record, &["subtype"]) == Some("compact_boundary") => {
                // The context is smaller now; its new size comes with the
                // next message.
                self.context = 0;
                step.event(ThreadEvent::Compacted(Compaction {
                    automatic: str_at(&record, &["compact_metadata", "trigger"]) == Some("auto"),
                    tokens_before: u64_at(&record, &["compact_metadata", "pre_tokens"]),
                }));
            }
            Some("rate_limit_event") => {
                // Healthy again: a later warning is news.
                if str_at(&record, &["rate_limit_info", "status"]) == Some("allowed") {
                    self.limit = None;
                }
                if let Some(limit) = rate_limit(&record)
                    && self.limit != Some(limit)
                {
                    self.limit = Some(limit);
                    step.event(ThreadEvent::UsageLimit(limit));
                }
            }
            Some("result") => self.result(&record, &mut step),
            Some("control_request") => self.control(&record, &mut step),
            // The CLI gave up on a request, such as a permission prompt.
            Some("control_cancel_request") => {
                let id = str_at(&record, &["request_id"])
                    .or_else(|| str_at(&record, &["request", "request_id"]))
                    .unwrap_or_default()
                    .to_owned();
                let question = QuestionId(id.clone());
                let approval = ApprovalId(id);
                if self.approvals.remove(&approval).is_some() {
                    step.event(ThreadEvent::ApprovalResolved(approval));
                }
                if self.questions.remove(&question).is_some() {
                    step.event(ThreadEvent::QuestionResolved(question));
                }
            }
            Some("control_response")
                if str_at(&record, &["response", "subtype"]) == Some("error") =>
            {
                step.event(ThreadEvent::Warning(owned(&record, &["response", "error"])));
            }
            // The reply to `initialize`, the first request.
            Some("control_response")
                if str_at(&record, &["response", "request_id"]) == Some("atur-1") =>
            {
                if let Some(reply) = at(&record, &["response", "response"]) {
                    let commands = crate::claude_commands(reply);
                    if !commands.is_empty() {
                        step.event(ThreadEvent::Commands(commands));
                    }
                }
            }
            _ => {}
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
        if !self.in_turn || self.failed.is_some() {
            self.send_prompt(&mut step, prompt);
            return step;
        }
        // The CLI reads it at the turn's next step.
        let (message, uuid) = self.user_message(&prompt);
        self.unread_steers.push(uuid);
        step.send(message);
        step
    }

    fn interrupt(&mut self) -> Step {
        let mut step = Step::default();
        if self.in_turn {
            self.interrupting = true;
            drop_queued(&mut step, &mut self.queued);
            self.control_request(&mut step, json!({ "subtype": "interrupt" }));
        }
        step
    }

    fn answer(&mut self, approval: &ApprovalId, decision: Decision) -> Step {
        let mut step = Step::default();
        let Some(pending) = self.approvals.remove(approval) else {
            return step;
        };
        let response = match decision {
            Decision::Allow => json!({ "behavior": "allow", "updatedInput": pending.input }),
            Decision::AllowForSession => {
                let mut allow = json!({ "behavior": "allow", "updatedInput": pending.input });
                // Without suggestions there is nothing to remember: a plain allow.
                if pending
                    .suggestions
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                {
                    allow["updatedPermissions"] = pending.suggestions;
                }
                allow
            }
            Decision::Deny => json!({ "behavior": "deny", "message": "The user denied this." }),
            Decision::DenyAndStop => {
                self.interrupting = self.in_turn;
                drop_queued(&mut step, &mut self.queued);
                json!({ "behavior": "deny", "message": "The user denied this and stopped the turn.", "interrupt": true })
            }
        };
        step.send(json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": pending.request_id, "response": response },
        }));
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
        let response = match answers {
            Some(answers) => {
                let mut input = pending.input;
                input["answers"] = question_answers(&pending.questions, &answers);
                json!({ "behavior": "allow", "updatedInput": input })
            }
            None => json!({ "behavior": "deny", "message": "The user declined to answer." }),
        };
        step.send(json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": pending.request_id, "response": response },
        }));
        step
    }

    fn closed(&mut self) -> Step {
        let mut step = Step::default();
        resolve_all(&mut step, &mut self.approvals);
        resolve_questions(&mut step, &mut self.questions);
        if self.in_turn {
            self.in_turn = false;
            step.event(ThreadEvent::TurnFinished(TurnOutcome::Failed(
                EXITED.to_owned(),
            )));
        }
        // A steer that was to run as a turn of its own never will.
        if std::mem::take(&mut self.steer_turn) {
            fail_prompt(&mut step, EXITED);
        }
        self.unread_steers.clear();
        for _ in std::mem::take(&mut self.queued) {
            fail_prompt(&mut step, EXITED);
        }
        self.failed = Some(EXITED.to_owned());
        step
    }
}
