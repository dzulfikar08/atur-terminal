//! The agent adapters' events as protocol events.

use atur_agent as agent;
use muxy_protocol::{
    AgentDecision, Approval, ExitedEvent, FailedOutcome, FileChange, FileChangeKind, FilesChanged,
    ItemText, MAX_AGENT_NAME, MAX_QUESTION_OPTIONS, MAX_QUESTION_TEXT, MAX_QUESTIONS, Question,
    QuestionOption, QuestionRequest, ReadyEvent, TextEvent, ThreadEvent, ToolFinished, ToolKind,
    ToolStarted, TurnDiffEvent, TurnFinishedEvent, TurnOutcome, TurnStartedEvent, Usage,
    is_agent_argument, is_invisible_format, truncate_event_text,
};

/// The most diff text one file change event carries; later diffs are left out.
const MAX_CHANGE_DIFFS: usize = 4 * 1024 * 1024;
/// The most files one change event lists, and the longest path, so one
/// record always fits a frame.
const MAX_CHANGES: usize = 1000;
const MAX_PATH: usize = 4096;
const MAX_APPROVAL_TITLE: usize = 16 * 1024;

/// A usage limit on the wire: at most 100%, with its reset in seconds even
/// when an agent wrote milliseconds.
fn usage_limit(limit: agent::UsageLimit) -> muxy_protocol::UsageLimitEvent {
    muxy_protocol::UsageLimitEvent {
        reached: limit.reached,
        used_percent: limit.used_percent.min(100),
        resets_at: if limit.resets_at > 100_000_000_000 {
            limit.resets_at / 1000
        } else {
            limit.resets_at
        },
    }
}

/// `None` for `ApprovalResolved`, which the thread reports itself with the
/// decision.
pub(super) fn event(event: agent::ThreadEvent) -> Option<ThreadEvent> {
    use agent::ThreadEvent as E;
    Some(match event {
        // Apps pass it to `--resume`, so it must pass their checks.
        E::Ready { session_id } if is_agent_argument(&session_id) => {
            ThreadEvent::Ready(ReadyEvent {
                agent_session: session_id,
            })
        }
        E::Ready { .. } => ThreadEvent::Warning(TextEvent {
            text: "The agent reported a session ID that can't be resumed.".to_owned(),
        }),
        E::TurnStarted => ThreadEvent::TurnStarted(TurnStartedEvent {}),
        E::TextDelta { item, delta } => ThreadEvent::TextDelta(item_text(item, delta)),
        E::Text { item, text } => ThreadEvent::Text(item_text(item, text)),
        E::PlanProposed { item, text } => ThreadEvent::PlanProposed(item_text(item, text)),
        E::ReasoningDelta { item, delta } => ThreadEvent::ReasoningDelta(item_text(item, delta)),
        E::ToolStarted {
            item,
            kind,
            title,
            parent,
        } => tool_started(item, kind, title, parent),
        E::ToolOutput { item, delta } => ThreadEvent::ToolOutput(item_text(item, delta)),
        E::ToolFinished { item, ok, output } => ThreadEvent::ToolFinished(ToolFinished {
            item: id(item),
            ok,
            output: output.map(cut),
        }),
        E::FilesChanged { item, changes } => files_changed(item, changes),
        E::TurnDiff { diff } => ThreadEvent::TurnDiff(TurnDiffEvent { diff: cut(diff) }),
        E::ApprovalRequested(approval)
            if approval.id.0.is_empty() || approval.id.0.len() > MAX_AGENT_NAME =>
        {
            ThreadEvent::Warning(TextEvent {
                text: cut(format!(
                    "The agent asked in a way Atur can't answer: {}",
                    approval.title
                )),
            })
        }
        E::ApprovalRequested(approval) => ThreadEvent::ApprovalRequested(self::approval(approval)),
        // Images are stored by the thread first (`images`), never
        // converted here.
        // The thread reports questions itself, as it holds them pending.
        E::ApprovalResolved(_)
        | E::QuestionRequested(_)
        | E::QuestionResolved(_)
        // The thread keeps these for its turns, not as records.
        | E::Unprompted
        | E::Checkpoint { .. }
        | E::Image { .. } => return None,
        E::Usage(usage) => ThreadEvent::Usage(Usage {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            output_tokens: usage.output_tokens,
            context_tokens: usage.context_tokens,
            context_window: usage.context_window,
        }),
        E::Compacted(compaction) => ThreadEvent::Compacted(muxy_protocol::CompactedEvent {
            automatic: compaction.automatic,
            tokens_before: compaction.tokens_before,
        }),
        E::UsageLimit(limit) => ThreadEvent::UsageLimit(usage_limit(limit)),
        E::Title(text) => ThreadEvent::Title(TextEvent {
            text: cut_to(
                text.chars().filter(|c| !is_invisible_format(*c)).collect(),
                MAX_AGENT_NAME,
            ),
        }),
        E::Warning(text) => ThreadEvent::Warning(TextEvent { text: cut(text) }),
        E::TurnFinished(outcome) => ThreadEvent::TurnFinished(TurnFinishedEvent {
            outcome: match outcome {
                agent::TurnOutcome::Completed => TurnOutcome::Completed,
                agent::TurnOutcome::Interrupted => TurnOutcome::Interrupted,
                agent::TurnOutcome::Failed(reason) => TurnOutcome::Failed(FailedOutcome {
                    reason: cut(reason),
                }),
            },
        }),
        E::Commands(commands) => ThreadEvent::Commands(muxy_protocol::CommandsEvent {
            commands: self::commands(commands),
        }),
        E::Background(tasks) => ThreadEvent::Background(background(tasks)),
        E::Exited { code } => ThreadEvent::Exited(ExitedEvent { code }),
    })
}

fn files_changed(item: String, changes: Vec<agent::FileChange>) -> ThreadEvent {
    let mut budget = MAX_CHANGE_DIFFS;
    ThreadEvent::FilesChanged(FilesChanged {
        item: id(item),
        changes: changes
            .into_iter()
            .take(MAX_CHANGES)
            .map(|change| FileChange {
                path: cut_to(change.path, MAX_PATH),
                kind: match change.kind {
                    agent::FileChangeKind::Add => FileChangeKind::Add,
                    agent::FileChangeKind::Update => FileChangeKind::Update,
                    agent::FileChangeKind::Delete => FileChangeKind::Delete,
                },
                diff: change.diff.map(cut).filter(|diff| {
                    let fits = diff.len() <= budget;
                    budget = budget.saturating_sub(diff.len());
                    fits
                }),
            })
            .collect(),
    })
}

/// An agent's background tasks as apps take them: all counted, the first
/// [`muxy_protocol::MAX_BACKGROUND_TASKS`] named.
fn background(tasks: Vec<agent::BackgroundTask>) -> muxy_protocol::BackgroundEvent {
    muxy_protocol::BackgroundEvent {
        count: u32::try_from(tasks.len()).unwrap_or(u32::MAX),
        tasks: tasks
            .into_iter()
            .filter(|task| !task.id.is_empty() && task.id.len() <= MAX_AGENT_NAME)
            .take(muxy_protocol::MAX_BACKGROUND_TASKS)
            .map(|task| muxy_protocol::BackgroundTask {
                id: task.id,
                kind: tool_kind(task.kind),
                title: cut_to(task.title, muxy_protocol::MAX_COMMAND_TEXT),
            })
            .collect(),
    }
}

/// An agent's commands as apps take them: at most
/// [`muxy_protocol::MAX_AGENT_COMMANDS`], names that fit, long descriptions
/// cut.
pub(super) fn commands(commands: Vec<agent::AgentCommand>) -> Vec<muxy_protocol::AgentCommand> {
    commands
        .into_iter()
        .filter(|command| !command.name.is_empty() && command.name.len() <= MAX_AGENT_NAME)
        .take(muxy_protocol::MAX_AGENT_COMMANDS)
        .map(|command| muxy_protocol::AgentCommand {
            name: command.name,
            description: cut_to(command.description, muxy_protocol::MAX_COMMAND_TEXT),
            hint: cut_to(command.hint, muxy_protocol::MAX_COMMAND_TEXT),
        })
        .collect()
}

/// An agent's questions as apps take them: texts cut, each question with
/// at most [`MAX_QUESTION_OPTIONS`] options, and a text field wherever no
/// option is left to pick. `None` when nothing is left to ask, there are
/// more than [`MAX_QUESTIONS`] questions (the adapters answer by position,
/// so a cut list would leave the rest unanswered), or the ID is unusable;
/// the thread declines such a question.
pub(super) fn question(prompt: agent::QuestionPrompt) -> Option<QuestionRequest> {
    if prompt.questions.len() > MAX_QUESTIONS {
        return None;
    }
    let text = |text: String| cut_to(text, MAX_QUESTION_TEXT);
    let questions: Vec<Question> = prompt
        .questions
        .into_iter()
        .map(|question| {
            let options: Vec<QuestionOption> = question
                .options
                .into_iter()
                .filter(|option| !option.label.is_empty())
                .take(MAX_QUESTION_OPTIONS)
                .map(|option| QuestionOption {
                    label: text(option.label),
                    description: text(option.description),
                })
                .collect();
            Question {
                header: text(question.header),
                text: text(question.text),
                allow_text: question.allow_text || options.is_empty(),
                options,
                multi_select: question.multi_select,
            }
        })
        .collect();
    if questions.is_empty() || prompt.id.0.is_empty() || prompt.id.0.len() > MAX_AGENT_NAME {
        return None;
    }
    Some(QuestionRequest {
        id: prompt.id.0,
        item: prompt.item.map(id),
        questions,
    })
}

/// The user's answers as the adapters take them.
pub(super) fn answers(answers: Vec<muxy_protocol::QuestionAnswer>) -> Vec<agent::QuestionAnswer> {
    answers
        .into_iter()
        .map(|answer| agent::QuestionAnswer {
            selected: answer.selected,
            text: answer.text,
        })
        .collect()
}

pub(super) fn approval(approval: agent::Approval) -> Approval {
    Approval {
        id: approval.id.0,
        kind: tool_kind(approval.kind),
        // Up to 512 wait at once, and all of them are in an Opened reply.
        title: cut_to(approval.title, MAX_APPROVAL_TITLE),
        item: approval.item.map(id),
        can_allow_for_session: approval.can_allow_for_session,
    }
}

pub(super) fn decision(decision: AgentDecision) -> Option<agent::Decision> {
    match decision {
        AgentDecision::Allow => Some(agent::Decision::Allow),
        AgentDecision::AllowForSession => Some(agent::Decision::AllowForSession),
        AgentDecision::Deny => Some(agent::Decision::Deny),
        AgentDecision::DenyAndStop => Some(agent::Decision::DenyAndStop),
        AgentDecision::Unrecognized(_) => None,
    }
}

fn tool_started(
    item: String,
    kind: agent::ToolKind,
    title: String,
    parent: Option<String>,
) -> ThreadEvent {
    ThreadEvent::ToolStarted(ToolStarted {
        item: id(item),
        kind: tool_kind(kind),
        title: cut(title),
        parent: parent.map(id),
    })
}

fn tool_kind(kind: agent::ToolKind) -> ToolKind {
    match kind {
        agent::ToolKind::Command => ToolKind::Command,
        agent::ToolKind::Edit => ToolKind::Edit,
        agent::ToolKind::Read => ToolKind::Read,
        agent::ToolKind::Search => ToolKind::Search,
        agent::ToolKind::Fetch => ToolKind::Fetch,
        agent::ToolKind::Mcp => ToolKind::Mcp,
        agent::ToolKind::Other => ToolKind::Other,
        agent::ToolKind::Subagent => ToolKind::Subagent,
    }
}

fn item_text(item: String, text: String) -> ItemText {
    ItemText {
        item: id(item),
        text: cut(text),
    }
}

/// An item ID, which apps match records by.
pub(super) fn id(item: String) -> String {
    cut_to(item, MAX_AGENT_NAME)
}

pub(super) fn cut(mut text: String) -> String {
    truncate_event_text(&mut text);
    text
}

/// Cuts `text` to `max` bytes at a character boundary.
pub(super) fn cut_to(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Roughly how many bytes an event takes encoded, for packing messages.
pub(crate) fn weight(event: &ThreadEvent) -> usize {
    let texts = match event {
        ThreadEvent::Prompt(prompt) => prompt.text.len(),
        ThreadEvent::Ready(ready) => ready.agent_session.len(),
        ThreadEvent::TextDelta(text)
        | ThreadEvent::Text(text)
        | ThreadEvent::ReasoningDelta(text)
        | ThreadEvent::ToolOutput(text)
        | ThreadEvent::PlanProposed(text) => text.item.len() + text.text.len(),
        ThreadEvent::ToolStarted(tool) => {
            tool.item.len() + tool.title.len() + tool.parent.as_ref().map_or(0, String::len)
        }
        ThreadEvent::ToolFinished(tool) => {
            tool.item.len() + tool.output.as_ref().map_or(0, String::len)
        }
        ThreadEvent::FilesChanged(files) => {
            files.item.len()
                + files
                    .changes
                    .iter()
                    .map(|change| {
                        change.path.len() + change.diff.as_ref().map_or(0, String::len) + 8
                    })
                    .sum::<usize>()
        }
        ThreadEvent::TurnDiff(diff) => diff.diff.len(),
        ThreadEvent::ApprovalRequested(approval) => {
            approval.id.len() + approval.title.len() + approval.item.as_ref().map_or(0, String::len)
        }
        ThreadEvent::ApprovalResolved(resolved) => resolved.id.len(),
        ThreadEvent::QuestionRequested(request) => {
            request.id.len()
                + request.item.as_ref().map_or(0, String::len)
                + request
                    .questions
                    .iter()
                    .map(|question| {
                        question.header.len()
                            + question.text.len()
                            + question
                                .options
                                .iter()
                                .map(|option| option.label.len() + option.description.len() + 8)
                                .sum::<usize>()
                            + 8
                    })
                    .sum::<usize>()
        }
        ThreadEvent::QuestionResolved(resolved) => resolved.id.len(),
        ThreadEvent::Title(text) | ThreadEvent::Warning(text) => text.text.len(),
        ThreadEvent::Image(image) => image.item.len() + image.hash.len() + 24,
        ThreadEvent::Linked(linked) => linked.link.as_ref().map_or(0, |link| {
            link.label.len() + link.title.len() + link.url.len()
        }),
        ThreadEvent::TurnFinished(finished) => match &finished.outcome {
            TurnOutcome::Failed(failed) => failed.reason.len(),
            _ => 0,
        },
        ThreadEvent::Queue(queue) => queue
            .prompts
            .iter()
            .map(|prompt| prompt.text.len() + prompt.images.len() * 128 + 16)
            .sum(),
        ThreadEvent::Commands(commands) => commands
            .commands
            .iter()
            .map(|command| command.name.len() + command.description.len() + command.hint.len())
            .sum(),
        ThreadEvent::Background(background) => background
            .tasks
            .iter()
            .map(|task| task.id.len() + task.title.len() + 8)
            .sum(),
        _ => 0,
    };
    texts + 32
}
