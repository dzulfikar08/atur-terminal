//! A thread's records as the entries its pane shows: prompts, replies,
//! reasoning, tool calls, file changes, diffs, approvals, questions and notices.

use std::collections::HashMap;

use super::diff::TurnChanges;
use muxy_protocol::{
    AgentDecision, AgentState, Approval, CheckpointEvent, FileChange, QuestionRequest, ThreadEvent,
    ThreadLink, ThreadRecord, ToolKind, TurnOutcome, Usage,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Prompt(String),
    Reply(String),
    Reasoning(String),
    Tool(Tool),
    Files(Vec<FileChange>),
    /// The diff of a turn's changes, the latest one the agent reported.
    Diff(String),
    Approval(Approval, Answer),
    Question(QuestionRequest, Reply),
    /// A plan the agent proposed in plan mode, in Markdown.
    Plan(Plan),
    Notice(Tone, String),
    /// The agent compacted its context; whether it did on its own.
    Compacted(bool),
    /// A usage limit that is near or reached.
    Limit(muxy_protocol::UsageLimitEvent),
    /// An image the agent saw or showed; the pane reads its bytes from the
    /// server.
    Image(muxy_protocol::ImageEvent),
    /// An image the user sent with a prompt, shown before its text.
    PromptImage(muxy_protocol::ImageEvent),
    /// How long a turn took, as its closing divider, for a turn that had no
    /// work row to show it on; in whole seconds.
    Worked(u64),
}

/// A plan the agent proposed ([`ThreadEvent::PlanProposed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The agent's ID of the plan; names the file it is saved to.
    pub(crate) item: String,
    pub(crate) text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tool {
    pub(crate) kind: ToolKind,
    pub(crate) title: String,
    pub(crate) output: String,
    /// `None` while it runs.
    pub(crate) ok: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Waiting,
    Decided(AgentDecision),
    /// The agent withdrew it or its turn ended first.
    Withdrawn,
}

/// What became of a question the agent asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Waiting,
    Answered,
    /// Declined, or withdrawn by the agent or the end of its turn.
    Skipped,
}

/// Which side drives the agent session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    Thread,
    /// A terminal session the thread was handed to.
    Terminal(muxy_protocol::SessionId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Part {
    Reply,
    Reasoning,
    Tool,
    Files,
    Plan,
}

/// A run of the agent's work between what it says: thinking, tools, file
/// changes and diffs, shown folded as one "Worked for" row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Work {
    /// Its first entry, which shows the row.
    pub(crate) first: usize,
    /// Its last entry.
    pub(crate) last: usize,
    /// How many entries it holds; an image a tool showed sits between
    /// them without counting.
    pub(crate) members: usize,
    /// When its first and latest records came, in milliseconds.
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// Something it holds still runs.
    pub(crate) running: bool,
}

impl Work {
    pub(crate) fn steps(&self) -> usize {
        self.members
    }

    /// How long it took, in whole seconds.
    pub(crate) fn seconds(&self) -> u64 {
        self.end.saturating_sub(self.start) / 1000
    }
}

/// A subagent's tool calls, which fold into the row of the call that ran it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Subagent {
    /// Its last child entry.
    pub(crate) last: usize,
    /// How many tool calls it made.
    pub(crate) calls: usize,
}

/// A turn that took less than this has no "Worked for" divider of its own.
const MIN_WORKED_SECONDS: u64 = 5;

/// How long something took, for "Worked for" and "You stopped after":
/// `less than a second`, `45s`, `2m 10s`, `1h 3m`.
pub(crate) fn duration(seconds: u64) -> String {
    let count = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    match seconds {
        0 => muxy_ui::tr!("less than a second").to_string(),
        1..60 => muxy_ui::tr!("%llds", count(seconds)).to_string(),
        60..3600 => {
            muxy_ui::tr!("%lldm %llds", count(seconds / 60), count(seconds % 60)).to_string()
        }
        _ => muxy_ui::tr!(
            "%lldh %lldm",
            count(seconds / 3600),
            count(seconds % 3600 / 60)
        )
        .to_string(),
    }
}

/// The records the conversation still has: without those from a rewind's
/// prompt (`to`, hidden itself) up to, not including, the rewind's own record,
/// which stay on disk but no longer happened as far as the conversation goes.
pub(crate) fn visible(records: &[ThreadRecord]) -> std::borrow::Cow<'_, [ThreadRecord]> {
    let hidden: Vec<(u64, u64)> = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Rewound(rewound) => Some((rewound.to, record.seq)),
            _ => None,
        })
        .collect();
    if hidden.is_empty() {
        return std::borrow::Cow::Borrowed(records);
    }
    std::borrow::Cow::Owned(
        records
            .iter()
            .filter(|record| {
                !hidden
                    .iter()
                    .any(|(to, at)| (*to..*at).contains(&record.seq))
            })
            .cloned()
            .collect(),
    )
}

/// The entries of a thread, built from its records in order.
#[derive(Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "separate facts of the thread"
)]
pub(crate) struct Transcript {
    entries: Vec<Entry>,
    /// The work run each entry belongs to, if any.
    work_of: Vec<Option<usize>>,
    works: Vec<Work>,
    /// The subagent call each entry belongs to, if it is one of its tool
    /// calls.
    parent_of: Vec<Option<usize>>,
    /// The tool calls of each subagent call's entry.
    subagents: HashMap<usize, Subagent>,
    /// The subagent entry that each of its tool calls' items belongs to.
    child_items: HashMap<String, usize>,
    /// The subagent entry the entry being added belongs to.
    next_parent: Option<usize>,
    /// When the running turn started, in milliseconds.
    turn_start: Option<u64>,
    /// How many work runs there were when the running turn started.
    works_before_turn: usize,
    /// The run the next work entry joins, until something else is said.
    open_work: Option<usize>,
    /// The time of the record being applied.
    now: u64,
    /// The latest turn failed.
    failed: bool,
    items: HashMap<(Part, String), usize>,
    /// The running turn's diff entry, replaced by later diffs of the turn.
    turn_diff: Option<usize>,
    /// The running turn's file diffs by item, for the panel of an agent that
    /// sends no turn diff; its last turn is then built from them.
    built: Vec<(String, String)>,
    /// The turns that changed files, oldest first: the diff panel's turns.
    turns: Vec<TurnChanges>,
    /// How many turns the records started, or showed a diff of.
    turn_count: usize,
    /// The first words of the latest prompt a turn has not taken yet.
    turn_hint: Option<String>,
    /// The number of the turn that started and has not finished.
    open_turn: Option<usize>,
    approvals: HashMap<String, usize>,
    pending: Vec<Approval>,
    questions: HashMap<String, usize>,
    pending_questions: Vec<QuestionRequest>,
    state: Option<AgentState>,
    title: Option<String>,
    usage: Option<Usage>,
    /// Who has the conversation, after the latest hand-off.
    holder: Option<Holder>,
    /// The thread's link after the latest change of it, if any.
    link: Option<ThreadLink>,
    /// The records changed the link, so `link` replaces the opened one.
    relinked: bool,
    /// The thread's settings after the latest change of them, if any.
    settings: Option<muxy_protocol::ThreadSettings>,
    /// The thread's queue after the latest change of it, if any.
    queue: Option<muxy_protocol::QueueEvent>,
    /// What the agent ran in the background after the latest change, if any.
    background: Option<muxy_protocol::BackgroundEvent>,
    /// The threads the records say this one delegated to.
    children: Vec<muxy_protocol::ThreadRef>,
    /// What waits for the user after the latest change of it, if any.
    held: Option<muxy_protocol::HeldEvent>,
    /// The latest turn ended: only a background subagent can still ask.
    ended: bool,
    /// The commands the agent offered last, if it said.
    commands: Option<Vec<muxy_protocol::AgentCommand>>,
    /// The agent reported its session, which a terminal can continue.
    ready: bool,
    last_seq: u64,
    /// The record number of the record being applied.
    seq: u64,
    /// The prompt record that began the turn being read, if any.
    turn: Option<u64>,
    /// The prompt record each prompt entry shows.
    prompt_seq: HashMap<usize, u64>,
    /// The prompts another thread sent, by entry, and who sent them.
    senders: HashMap<usize, muxy_protocol::PromptFrom>,
    /// The turn (by its prompt record) each reply entry belongs to.
    reply_turn: HashMap<usize, u64>,
    /// The last reply entry of each turn.
    last_reply: HashMap<u64, usize>,
    /// What the server says can be done with each prompt.
    checkpoints: HashMap<u64, CheckpointEvent>,
    /// The notice of the latest go back that restored files, and where the
    /// files from before that restore are kept.
    restored: Option<(usize, String)>,
}

impl Transcript {
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The approvals waiting for an answer, oldest first.
    pub(crate) fn pending(&self) -> &[Approval] {
        &self.pending
    }

    /// The questions waiting for an answer, oldest first.
    pub(crate) fn pending_questions(&self) -> &[QuestionRequest] {
        &self.pending_questions
    }

    /// The agent's state, as far as the records tell.
    pub(crate) fn state(&self) -> Option<AgentState> {
        self.state
    }

    /// The turns that changed files, oldest first.
    pub(crate) fn turns(&self) -> &[TurnChanges] {
        &self.turns
    }

    /// The turn whose diff the entry `index` shows folded.
    pub(crate) fn turn_of(&self, index: usize) -> Option<&TurnChanges> {
        self.turns.iter().find(|turn| turn.entry == index)
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub(crate) fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// Who has the conversation, when the records tell of a hand-off.
    pub(crate) fn holder(&self) -> Option<Holder> {
        self.holder
    }

    /// The thread's link: after the latest change the records tell of, or
    /// `opened`, the link it had when it opened, when they tell of none.
    /// The thread's settings after the latest change in the records, if any.
    pub(crate) fn settings(&self) -> Option<&muxy_protocol::ThreadSettings> {
        self.settings.as_ref()
    }

    /// The commands the agent offered last, if the records say.
    pub(crate) fn commands(&self) -> Option<&[muxy_protocol::AgentCommand]> {
        self.commands.as_deref()
    }

    /// The thread's queue after the latest change in the records, if any.
    pub(crate) fn queue(&self) -> Option<&muxy_protocol::QueueEvent> {
        self.queue.as_ref()
    }

    /// What the agent runs in the background, if the records say.
    pub(crate) fn background(&self) -> Option<&muxy_protocol::BackgroundEvent> {
        self.background.as_ref()
    }

    /// The threads the records say this one delegated to, oldest first.
    pub(crate) fn children(&self) -> &[muxy_protocol::ThreadRef] {
        &self.children
    }

    /// What the records say waits for the user, if they say.
    pub(crate) fn held(&self) -> Option<muxy_protocol::HeldEvent> {
        self.held
    }

    pub(crate) fn link<'a>(&'a self, opened: Option<&'a ThreadLink>) -> Option<&'a ThreadLink> {
        if self.relinked {
            self.link.as_ref()
        } else {
            opened
        }
    }

    /// The record number of the prompt the entry `index` shows.
    pub(crate) fn prompt_record(&self, index: usize) -> Option<u64> {
        self.prompt_seq.get(&index).copied()
    }

    /// Who sent the prompt at entry `index`, when another thread did.
    pub(crate) fn sender(&self, index: usize) -> Option<&muxy_protocol::PromptFrom> {
        self.senders.get(&index)
    }

    /// Where the files from before a restore are kept, when the notice
    /// `index` is the latest go back that restored files: what **Undo** puts
    /// back.
    pub(crate) fn undoable(&self, index: usize) -> Option<&str> {
        self.restored
            .as_ref()
            .filter(|(entry, _)| *entry == index)
            .map(|(_, saved)| saved.as_str())
    }

    /// What the server says can be done with the prompt at record `prompt`.
    pub(crate) fn checkpoint(&self, prompt: u64) -> Option<&CheckpointEvent> {
        self.checkpoints.get(&prompt)
    }

    /// The turn (its prompt's record number) that ends with the reply entry
    /// `index`, when that reply is the turn's last: the place a fork
    /// continues from.
    pub(crate) fn turn_ending_with(&self, index: usize) -> Option<u64> {
        let turn = *self.reply_turn.get(&index)?;
        (self.last_reply.get(&turn) == Some(&index)).then_some(turn)
    }

    /// Whether the agent reported a session to continue.
    pub(crate) fn ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// The work run entry `index` belongs to.
    pub(crate) fn work(&self, index: usize) -> Option<&Work> {
        self.work_of
            .get(index)
            .copied()
            .flatten()
            .and_then(|work| self.works.get(work))
    }

    /// The subagent call entry `index` is a tool call of.
    pub(crate) fn parent(&self, index: usize) -> Option<usize> {
        self.parent_of.get(index).copied().flatten()
    }

    /// The tool calls of the subagent call at entry `index`, if it has run
    /// any.
    pub(crate) fn subagent(&self, index: usize) -> Option<&Subagent> {
        self.subagents.get(&index)
    }

    /// Whether the latest turn failed.
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Starts from the state a thread was opened with: approvals that wait
    /// even though their request is older than the records shown.
    pub(crate) fn set_pending(&mut self, pending: Vec<Approval>) {
        for approval in pending {
            if !self.pending.iter().any(|known| known.id == approval.id) {
                self.pending.push(approval);
            }
        }
    }

    /// Like [`Transcript::set_pending`], for questions.
    pub(crate) fn set_pending_questions(&mut self, pending: Vec<QuestionRequest>) {
        for question in pending {
            if !self
                .pending_questions
                .iter()
                .any(|known| known.id == question.id)
            {
                self.pending_questions.push(question);
            }
        }
    }

    /// Adds records after those it has; older or repeated ones are skipped.
    /// Returns the index of the first entry that changed or was added.
    pub(crate) fn apply(&mut self, records: &[ThreadRecord]) -> usize {
        let mut first = self.entries.len();
        for record in records {
            if record.seq <= self.last_seq {
                continue;
            }
            self.last_seq = record.seq;
            self.seq = record.seq;
            self.now = record.time;
            if let Some(changed) = self.event(&record.event) {
                // A subagent's row shows its calls, a work run's its length
                // and time.
                let changed = self
                    .parent(changed)
                    .map_or(changed, |parent| parent.min(changed));
                let changed = self.work(changed).map_or(changed, |work| work.first);
                first = first.min(changed);
            }
        }
        first
    }

    /// The entry index the event changed or added.
    #[allow(clippy::too_many_lines, reason = "one arm per kind of event")]
    fn event(&mut self, event: &ThreadEvent) -> Option<usize> {
        match event {
            ThreadEvent::Prompt(prompt) => {
                self.failed = false;
                let mut last = None;
                // The sender heads the message itself; a message of images
                // only has no bubble to put it in.
                let headed =
                    prompt.from.is_some() && (!prompt.text.is_empty() || prompt.images.is_empty());
                if let Some(from) = prompt.from.as_ref().filter(|_| !headed) {
                    last = Some(self.push(Entry::Notice(Tone::Info, super::family::sender(from))));
                }
                for image in &prompt.images {
                    last = Some(self.push(Entry::PromptImage(image.clone())));
                }
                if !prompt.text.is_empty() || last.is_none() {
                    let index = self.push(Entry::Prompt(prompt.text.clone()));
                    if let Some(from) = prompt.from.as_ref().filter(|_| headed) {
                        self.senders.insert(index, from.clone());
                    }
                    last = Some(index);
                }
                if !prompt.steer {
                    self.turn_hint = Some(super::diff::hint(&prompt.text));
                    self.turn = Some(self.seq);
                    if let Some(index) = last
                        .filter(|index| matches!(self.entries.get(*index), Some(Entry::Prompt(_))))
                    {
                        self.prompt_seq.insert(index, self.seq);
                    }
                }
                if prompt.steer {
                    last = Some(self.push(Entry::Notice(
                        Tone::Info,
                        muxy_ui::tr!("Sent into the running turn").to_string(),
                    )));
                }
                last
            }
            ThreadEvent::Delegated(child) => {
                self.children.push(child.clone());
                Some(self.push(Entry::Notice(
                    Tone::Info,
                    muxy_ui::tr!("Delegated to %@", child.title.as_str()).to_string(),
                )))
            }
            ThreadEvent::Held(held) => {
                self.held = Some(*held);
                None
            }
            ThreadEvent::TurnStarted(_) => {
                self.ended = false;
                self.turn_diff = None;
                self.built.clear();
                self.turn_count += 1;
                self.open_turn = Some(self.turn_count);
                self.turn_start = Some(self.now);
                self.works_before_turn = self.works.len();
                self.state = Some(AgentState::Working);
                None
            }
            ThreadEvent::TextDelta(text) => {
                let index = self.append(Part::Reply, &text.item, &text.text);
                self.in_turn(index);
                Some(index)
            }
            ThreadEvent::Text(text) => {
                let index = self.item(Part::Reply, &text.item, || Entry::Reply(String::new()));
                if let Entry::Reply(reply) = &mut self.entries[index] {
                    reply.clone_from(&text.text);
                }
                self.in_turn(index);
                Some(index)
            }
            ThreadEvent::Checkpoint(checkpoint) => {
                // Only what the buttons show changes, not the entries.
                self.checkpoints
                    .insert(checkpoint.prompt, checkpoint.clone());
                None
            }
            ThreadEvent::Rewound(rewound) => {
                // The server stopped the agent to go back.
                self.background = Some(muxy_protocol::BackgroundEvent::default());
                // What was hidden can't be gone back to any more.
                self.checkpoints.retain(|prompt, _| *prompt < rewound.to);
                let mut text = muxy_ui::tr!("Went back to an earlier message").to_string();
                if rewound.files {
                    text = format!(
                        "{text}. {}",
                        muxy_ui::tr!("Files restored; your files from before are saved first")
                    );
                }
                if !rewound.not_restored.is_empty() {
                    text = format!(
                        "{text}. {}",
                        muxy_ui::tr!(
                            "Left as they are, to keep files Atur can't bring back: %@",
                            rewound.not_restored.join(", ").as_str()
                        )
                    );
                }
                let index = self.push(Entry::Notice(Tone::Info, text));
                self.restored = rewound
                    .files
                    .then(|| rewound.saved.clone())
                    .flatten()
                    .map(|saved| (index, saved));
                Some(index)
            }
            ThreadEvent::ReasoningDelta(text) => {
                Some(self.append(Part::Reasoning, &text.item, &text.text))
            }
            ThreadEvent::ToolStarted(started) => {
                self.next_parent = started
                    .parent
                    .as_ref()
                    .and_then(|parent| self.items.get(&(Part::Tool, parent.clone())))
                    .copied();
                let index = self.item(Part::Tool, &started.item, || {
                    Entry::Tool(Tool {
                        kind: started.kind,
                        title: started.title.clone(),
                        output: String::new(),
                        ok: None,
                    })
                });
                if let Entry::Tool(tool) = &mut self.entries[index] {
                    tool.kind = started.kind;
                    tool.title.clone_from(&started.title);
                }
                if let Some(parent) = self.parent(index) {
                    self.child_items.insert(started.item.clone(), parent);
                }
                Some(index)
            }
            ThreadEvent::ToolOutput(text) => Some(self.append(Part::Tool, &text.item, &text.text)),
            ThreadEvent::ToolFinished(finished) => {
                let index = self.item(Part::Tool, &finished.item, || {
                    Entry::Tool(Tool {
                        kind: ToolKind::Other,
                        title: String::new(),
                        output: String::new(),
                        ok: None,
                    })
                });
                if let Entry::Tool(tool) = &mut self.entries[index] {
                    tool.ok = Some(finished.ok);
                    if let Some(output) = &finished.output {
                        tool.output.clone_from(output);
                    }
                }
                Some(index)
            }
            ThreadEvent::FilesChanged(files) => {
                self.next_parent = self.child_items.get(&files.item).copied();
                let index = self.item(Part::Files, &files.item, || Entry::Files(Vec::new()));
                if let Entry::Files(changes) = &mut self.entries[index] {
                    changes.clone_from(&files.changes);
                }
                self.build_turn(&files.item, &files.changes, index);
                Some(index)
            }
            ThreadEvent::TurnDiff(diff) => Some(self.turn_diff(&diff.diff)),
            ThreadEvent::ApprovalRequested(approval) => {
                self.state = Some(AgentState::Blocked);
                if !self.pending.iter().any(|known| known.id == approval.id) {
                    self.pending.push(approval.clone());
                }
                let index = self.push(Entry::Approval(approval.clone(), Answer::Waiting));
                self.approvals.insert(approval.id.clone(), index);
                Some(index)
            }
            ThreadEvent::ApprovalResolved(resolved) => {
                self.pending.retain(|approval| approval.id != resolved.id);
                self.unblock();
                let index = self.approvals.get(&resolved.id).copied()?;
                if let Entry::Approval(_, answer) = &mut self.entries[index] {
                    *answer = resolved.decision.map_or(Answer::Withdrawn, Answer::Decided);
                }
                Some(index)
            }
            ThreadEvent::QuestionRequested(request) => {
                self.state = Some(AgentState::Blocked);
                if !self
                    .pending_questions
                    .iter()
                    .any(|known| known.id == request.id)
                {
                    self.pending_questions.push(request.clone());
                }
                let index = self.push(Entry::Question(request.clone(), Reply::Waiting));
                self.questions.insert(request.id.clone(), index);
                Some(index)
            }
            ThreadEvent::QuestionResolved(resolved) => {
                self.pending_questions
                    .retain(|question| question.id != resolved.id);
                self.unblock();
                let index = self.questions.get(&resolved.id).copied()?;
                if let Entry::Question(_, reply) = &mut self.entries[index] {
                    *reply = if resolved.answered {
                        Reply::Answered
                    } else {
                        Reply::Skipped
                    };
                }
                Some(index)
            }
            ThreadEvent::PlanProposed(plan) => {
                let index = self.item(Part::Plan, &plan.item, || {
                    Entry::Plan(Plan {
                        item: plan.item.clone(),
                        text: String::new(),
                    })
                });
                if let Entry::Plan(shown) = &mut self.entries[index] {
                    shown.text.clone_from(&plan.text);
                }
                Some(index)
            }
            ThreadEvent::Usage(usage) => {
                // A report without the context's size keeps the last one.
                let mut usage = *usage;
                if let Some(known) = self.usage {
                    if usage.context_tokens == 0 {
                        usage.context_tokens = known.context_tokens;
                    }
                    if usage.context_window == 0 {
                        usage.context_window = known.context_window;
                    }
                }
                self.usage = Some(usage);
                None
            }
            ThreadEvent::Compacted(compacted) => {
                // The context is smaller now; the next report says by how
                // much.
                if let Some(usage) = &mut self.usage {
                    usage.context_tokens = 0;
                }
                Some(self.push(Entry::Compacted(compacted.automatic)))
            }
            ThreadEvent::UsageLimit(limit) => {
                // The agent repeats a limit that stands; the line shows once
                // until the user writes again.
                let same = |other: &muxy_protocol::UsageLimitEvent| {
                    other.reached == limit.reached
                        && (other.resets_at == limit.resets_at
                            // Nothing new when it adds no time to a reached one.
                            || (limit.reached && limit.resets_at == 0))
                        && (limit.reached || other.used_percent == limit.used_percent)
                };
                let repeated = self
                    .entries
                    .iter()
                    .rev()
                    .take_while(|entry| !matches!(entry, Entry::Prompt(_)))
                    .any(|entry| matches!(entry, Entry::Limit(other) if same(other)));
                (!repeated).then(|| self.push(Entry::Limit(*limit)))
            }
            ThreadEvent::Title(title) => {
                self.title = Some(title.text.clone());
                None
            }
            ThreadEvent::Warning(warning) => {
                Some(self.push(Entry::Notice(Tone::Warning, warning.text.clone())))
            }
            ThreadEvent::TurnFinished(finished) => {
                self.ended = true;
                self.state = Some(if self.pending.is_empty() {
                    AgentState::Done
                } else {
                    AgentState::Blocked
                });
                self.turn_diff = None;
                self.built.clear();
                self.turn_hint = None;
                self.open_turn = None;
                // A turn's items are its own; the next turn starts afresh.
                self.items.clear();
                self.child_items.clear();
                self.close_work();
                let seconds = self
                    .turn_start
                    .take()
                    .map(|start| self.now.saturating_sub(start) / 1000);
                match &finished.outcome {
                    TurnOutcome::Interrupted => Some(
                        self.push(Entry::Notice(
                            Tone::Info,
                            match seconds {
                                // The turn's work row already says how long.
                                Some(_) if self.works.len() > self.works_before_turn => {
                                    muxy_ui::tr!("You stopped").to_string()
                                }
                                Some(seconds) => {
                                    muxy_ui::tr!("You stopped after %@", duration(seconds).as_str())
                                        .to_string()
                                }
                                None => muxy_ui::tr!("Interrupted").to_string(),
                            },
                        )),
                    ),
                    TurnOutcome::Completed
                        if self.works.len() == self.works_before_turn
                            && seconds.is_some_and(|seconds| seconds >= MIN_WORKED_SECONDS) =>
                    {
                        seconds.map(|seconds| self.push(Entry::Worked(seconds)))
                    }
                    TurnOutcome::Failed(failed) => {
                        self.failed = true;
                        let reason = failed.reason.trim();
                        // Agents often say why as their reply too; once is enough.
                        if let Some(last) = self.entries.len().checked_sub(1)
                            && matches!(&self.entries[last], Entry::Reply(text) if text.trim() == reason)
                        {
                            self.entries[last] = Entry::Notice(Tone::Error, reason.to_owned());
                            return Some(last);
                        }
                        Some(self.push(Entry::Notice(Tone::Error, failed.reason.clone())))
                    }
                    _ => None,
                }
            }
            ThreadEvent::Exited(exited) => {
                self.background = Some(muxy_protocol::BackgroundEvent::default());
                self.state = Some(AgentState::Idle);
                self.turn_diff = None;
                self.built.clear();
                self.open_turn = None;
                self.turn_start = None;
                self.items.clear();
                self.child_items.clear();
                self.close_work();
                match exited.code {
                    Some(code) if code != 0 => Some(self.push(Entry::Notice(
                        Tone::Warning,
                        format!("The agent exited with code {code}."),
                    ))),
                    _ => None,
                }
            }
            ThreadEvent::HandedOff(handed) => {
                self.holder = Some(handed.terminal.map_or(Holder::Thread, Holder::Terminal));
                self.state = Some(AgentState::Idle);
                self.items.clear();
                Some(self.push(Entry::Notice(
                    Tone::Info,
                    if handed.terminal.is_some() {
                        muxy_ui::tr!("Continued in a terminal").to_string()
                    } else {
                        muxy_ui::tr!("Back from the terminal").to_string()
                    },
                )))
            }
            ThreadEvent::Linked(linked) => {
                self.link.clone_from(&linked.link);
                self.relinked = true;
                Some(self.push(Entry::Notice(
                    Tone::Info,
                    match &linked.link {
                        Some(link) => muxy_ui::tr!("Linked to %@", link.label.as_str()).to_string(),
                        None => muxy_ui::tr!("Link removed").to_string(),
                    },
                )))
            }
            ThreadEvent::Image(image) => {
                self.next_parent = self.child_items.get(&image.item).copied();
                Some(self.push(Entry::Image(image.clone())))
            }
            ThreadEvent::Queue(queue) => {
                self.queue = Some(queue.clone());
                None
            }
            ThreadEvent::Background(background) => {
                self.background = Some(background.clone());
                None
            }
            ThreadEvent::Commands(commands) => {
                self.commands = Some(commands.commands.clone());
                None
            }
            ThreadEvent::Configured(settings) => {
                self.settings = Some(settings.clone());
                let model = settings
                    .model
                    .clone()
                    .unwrap_or_else(|| muxy_ui::tr!("the default model").to_string());
                let mut parts = vec![model];
                parts.extend(
                    settings
                        .effort
                        .as_deref()
                        .map(|effort| super::settings::effort_label(effort).to_string()),
                );
                if settings.fast {
                    parts.push(muxy_ui::tr!("fast").to_string());
                }
                if settings.plan {
                    parts.push(muxy_ui::tr!("plan mode").to_string());
                }
                Some(self.push(Entry::Notice(
                    Tone::Info,
                    muxy_ui::tr!("Now using %@", parts.join(" · ").as_str()).to_string(),
                )))
            }
            ThreadEvent::Ready(_) => {
                self.ready = true;
                None
            }
            // The header reads the pull requests again.
            ThreadEvent::PullRequests(_) | ThreadEvent::Unrecognized(_) => None,
        }
    }

    /// Shows the running turn's diff, replacing the one it showed before.
    /// Records that start mid-turn, from a history cut short, count a turn
    /// of their own.
    fn turn_diff(&mut self, diff: &str) -> usize {
        // The seq of a built turn this diff replaces, which keeps naming it.
        let mut kept_seq = None;
        if !self.built.is_empty() {
            // The agent's own diff of the turn replaces the one built.
            self.built.clear();
            if let Some(built) = self.turns.pop() {
                kept_seq = Some(built.seq);
                self.turn_hint = Some(built.hint);
            }
        }
        if let Some(index) = self.turn_diff {
            self.entries[index] = Entry::Diff(diff.to_owned());
            if let Some(turn) = self.turns.last_mut() {
                turn.update(diff.to_owned());
            }
            return index;
        }
        if self.open_turn.is_none() {
            self.turn_count += 1;
            self.open_turn = Some(self.turn_count);
        }
        let index = self.push(Entry::Diff(diff.to_owned()));
        self.turn_diff = Some(index);
        self.turns.push(TurnChanges::new(
            kept_seq.unwrap_or(self.last_seq),
            self.turn_count,
            self.turn_hint.take().unwrap_or_default(),
            index,
            diff.to_owned(),
        ));
        index
    }

    /// Builds the running turn's panel diff from the diffs of its changed
    /// files, in order, unless the agent sends a diff of the turn itself.
    /// `entry` is the Files entry of `item`; the first one names the turn.
    fn build_turn(&mut self, item: &str, changes: &[FileChange], entry: usize) {
        if self.turn_diff.is_some() {
            return;
        }
        let mut text = String::new();
        // Only diffs that name their file; Codex's are bare hunks or plain
        // content, and it sends a turn diff of its own.
        let named = |diff: &&str| diff.starts_with("--- ") || diff.starts_with("diff --git ");
        for diff in changes
            .iter()
            .filter_map(|change| change.diff.as_deref())
            .filter(named)
        {
            text.push_str(diff);
            if !diff.ends_with('\n') {
                text.push('\n');
            }
        }
        let had_built = !self.built.is_empty();
        match self.built.iter().position(|(known, _)| known == item) {
            Some(at) if text.is_empty() => {
                self.built.remove(at);
            }
            Some(at) => self.built[at].1 = text,
            None if text.is_empty() => {}
            None => self.built.push((item.to_owned(), text)),
        }
        let joined: String = self.built.iter().map(|(_, text)| text.as_str()).collect();
        if had_built {
            if self.built.is_empty() {
                self.turns.pop();
            } else if let Some(turn) = self.turns.last_mut() {
                turn.update(joined);
            }
        } else if !self.built.is_empty() {
            if self.open_turn.is_none() {
                self.turn_count += 1;
                self.open_turn = Some(self.turn_count);
            }
            self.turns.push(TurnChanges::new(
                self.last_seq,
                self.turn_count,
                self.turn_hint.take().unwrap_or_default(),
                entry,
                joined,
            ));
        }
    }

    /// The agent works on once nothing waits for the user.
    fn unblock(&mut self) {
        if self.pending.is_empty()
            && self.pending_questions.is_empty()
            && self.state == Some(AgentState::Blocked)
        {
            self.state = Some(if self.ended {
                AgentState::Done
            } else {
                AgentState::Working
            });
        }
    }

    /// Notes that the reply entry `index` belongs to the turn being read.
    fn in_turn(&mut self, index: usize) {
        if let Some(turn) = self.turn {
            self.reply_turn.insert(index, turn);
            let latest = self.last_reply.entry(turn).or_insert(index);
            *latest = (*latest).max(index);
        }
    }

    fn push(&mut self, entry: Entry) -> usize {
        let index = self.entries.len();
        let parent = self.next_parent.take();
        let work = if let Some(parent) = parent {
            // A subagent's call folds into its row, outside the work runs.
            let run = self.subagents.entry(parent).or_insert(Subagent {
                last: index,
                calls: 0,
            });
            run.last = index;
            run.calls += usize::from(matches!(entry, Entry::Tool(_)));
            self.touch(parent);
            None
        } else if matches!(
            entry,
            Entry::Reasoning(_) | Entry::Tool(_) | Entry::Files(_) | Entry::Diff(_)
        ) {
            let now = self.now;
            let work = if let Some(work) = self.open_work {
                let run = &mut self.works[work];
                run.last = index;
                run.members += 1;
                run.end = run.end.max(now);
                work
            } else {
                // The first run of a turn counts from the turn's start.
                let start = match self.turn_start {
                    Some(turn_start) if self.works.len() == self.works_before_turn => {
                        turn_start.min(now)
                    }
                    _ => now,
                };
                self.works.push(Work {
                    first: index,
                    last: index,
                    members: 1,
                    start,
                    end: now,
                    running: true,
                });
                self.works.len() - 1
            };
            self.open_work = Some(work);
            Some(work)
        } else {
            // What the agent says next ends the run, at this time; an image
            // a tool showed stays in view without ending it.
            if !matches!(entry, Entry::Image(_)) {
                self.close_work();
            }
            None
        };
        self.entries.push(entry);
        self.work_of.push(work);
        self.parent_of.push(parent);
        index
    }

    /// Ends the open work run, if any, now.
    fn close_work(&mut self) {
        if let Some(work) = self.open_work.take() {
            let run = &mut self.works[work];
            run.end = run.end.max(self.now);
            run.running = false;
        }
    }

    /// A later record for an entry already shown: its run lasts until now.
    fn touch(&mut self, index: usize) {
        let index = self.parent(index).unwrap_or(index);
        if let Some(Some(work)) = self.work_of.get(index).copied() {
            let run = &mut self.works[work];
            run.end = run.end.max(self.now);
        }
    }

    fn item(&mut self, part: Part, item: &str, new: impl FnOnce() -> Entry) -> usize {
        if let Some(&index) = self.items.get(&(part, item.to_owned())) {
            self.next_parent = None;
            self.touch(index);
            return index;
        }
        let index = self.push(new());
        self.items.insert((part, item.to_owned()), index);
        index
    }

    fn append(&mut self, part: Part, item: &str, text: &str) -> usize {
        let index = self.item(part, item, || match part {
            Part::Reasoning => Entry::Reasoning(String::new()),
            Part::Tool => Entry::Tool(Tool {
                kind: ToolKind::Other,
                title: String::new(),
                output: String::new(),
                ok: None,
            }),
            Part::Reply | Part::Files | Part::Plan => Entry::Reply(String::new()),
        });
        match &mut self.entries[index] {
            Entry::Reply(existing) | Entry::Reasoning(existing) => existing.push_str(text),
            Entry::Tool(tool) => tool.output.push_str(text),
            _ => {}
        }
        index
    }
}

/// One line of a unified diff, by how it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffLine {
    Added,
    Removed,
    Hunk,
    File,
    Context,
}

pub(crate) fn diff_line(line: &str) -> DiffLine {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
        DiffLine::File
    } else if line.starts_with("@@") {
        DiffLine::Hunk
    } else if line.starts_with('+') {
        DiffLine::Added
    } else if line.starts_with('-') {
        DiffLine::Removed
    } else {
        DiffLine::Context
    }
}

/// A part of a prompt: a run of `>` lines or a run of other lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PromptPart {
    /// The lines of a quote, without their `>`.
    Quote(String),
    Text(String),
}

/// A prompt split into its quotes and the text between them. Blank text
/// between two quotes is dropped, and text loses its blank edge lines.
pub(crate) fn prompt_parts(text: &str) -> Vec<PromptPart> {
    let mut parts: Vec<(bool, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        let quoted = line.trim_start().strip_prefix('>');
        let (is_quote, line) = match quoted {
            Some(rest) => (true, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (false, line),
        };
        match parts.last_mut() {
            Some((kind, lines)) if *kind == is_quote => lines.push(line),
            _ => parts.push((is_quote, vec![line])),
        }
    }
    parts
        .into_iter()
        .filter_map(|(is_quote, lines)| {
            let joined = lines.join("\n");
            if is_quote {
                Some(PromptPart::Quote(joined))
            } else {
                (!joined.trim().is_empty())
                    .then(|| PromptPart::Text(joined.trim_matches('\n').to_owned()))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use muxy_protocol::{
        ApprovalResolvedEvent, ExitedEvent, FailedOutcome, ItemText, PromptEvent, ToolFinished,
        ToolStarted, TurnDiffEvent, TurnFinishedEvent, TurnStartedEvent,
    };

    fn records(events: Vec<ThreadEvent>) -> Vec<ThreadRecord> {
        events
            .into_iter()
            .enumerate()
            .map(|(at, event)| ThreadRecord {
                seq: at as u64 + 1,
                time: 0,
                event,
            })
            .collect()
    }

    fn text(item: &str, text: &str) -> ItemText {
        ItemText {
            item: item.to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_prompt_shows_its_greater_than_lines_as_quotes() {
        assert_eq!(
            prompt_parts("> one\n>\n> two\nnote\n\n> three\n\nfine"),
            vec![
                PromptPart::Quote("one\n\ntwo".into()),
                PromptPart::Text("note".into()),
                PromptPart::Quote("three".into()),
                PromptPart::Text("fine".into()),
            ]
        );
        assert_eq!(
            prompt_parts("plain *text*\nin two lines"),
            vec![PromptPart::Text("plain *text*\nin two lines".into())]
        );
        assert!(prompt_parts("").is_empty());
    }

    #[test]
    fn a_question_blocks_the_thread_until_it_is_resolved() {
        let request = QuestionRequest {
            id: "q1".into(),
            item: None,
            questions: vec![muxy_protocol::Question {
                header: "Database".into(),
                text: "Which?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_text: true,
            }],
        };
        let resolved = |answered| {
            ThreadEvent::QuestionResolved(muxy_protocol::QuestionResolvedEvent {
                id: "q1".into(),
                answered,
            })
        };
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
            ThreadEvent::QuestionRequested(request.clone()),
        ]));
        assert_eq!(
            transcript.pending_questions(),
            std::slice::from_ref(&request)
        );
        assert_eq!(transcript.state(), Some(AgentState::Blocked));
        assert_eq!(
            transcript.entries(),
            [Entry::Question(request.clone(), Reply::Waiting)]
        );

        let mut answered = records(vec![resolved(true)]);
        answered[0].seq = 10;
        assert_eq!(transcript.apply(&answered), 0);
        assert!(transcript.pending_questions().is_empty());
        assert_eq!(transcript.state(), Some(AgentState::Working));
        assert_eq!(
            transcript.entries(),
            [Entry::Question(request.clone(), Reply::Answered)]
        );

        // Declined or withdrawn reads as not answered; and an approval that
        // still waits keeps the thread blocked.
        let mut transcript = Transcript::default();
        let approval = Approval {
            id: "p1".into(),
            kind: ToolKind::Command,
            title: "make".into(),
            item: None,
            can_allow_for_session: false,
        };
        transcript.apply(&records(vec![
            ThreadEvent::ApprovalRequested(approval),
            ThreadEvent::QuestionRequested(request.clone()),
            resolved(false),
        ]));
        assert_eq!(transcript.state(), Some(AgentState::Blocked));
        assert_eq!(
            transcript.entries()[1],
            Entry::Question(request, Reply::Skipped)
        );
    }

    #[test]
    fn a_turn_becomes_its_entries() {
        let approval = Approval {
            id: "p1".into(),
            kind: ToolKind::Command,
            title: "make".into(),
            item: Some("t".into()),
            can_allow_for_session: true,
        };
        let mut transcript = Transcript::default();
        let first = transcript.apply(&records(vec![
            ThreadEvent::Prompt(PromptEvent {
                text: "fix".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
            ThreadEvent::ReasoningDelta(text("r", "hm")),
            ThreadEvent::TextDelta(text("a", "Hel")),
            ThreadEvent::TextDelta(text("a", "lo")),
            ThreadEvent::ToolStarted(ToolStarted {
                item: "t".into(),
                kind: ToolKind::Command,
                title: "make".into(),
                parent: None,
            }),
            ThreadEvent::ApprovalRequested(approval.clone()),
        ]));
        assert_eq!(first, 0);
        assert_eq!(transcript.pending(), std::slice::from_ref(&approval));
        assert_eq!(transcript.state(), Some(AgentState::Blocked));

        let changed = transcript.apply(&records(vec![]));
        assert_eq!(changed, transcript.entries().len());
        let more: Vec<ThreadRecord> = records(vec![
            ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                id: "p1".into(),
                decision: Some(AgentDecision::Allow),
            }),
            ThreadEvent::ToolOutput(text("t", "ok\n")),
            ThreadEvent::ToolFinished(ToolFinished {
                item: "t".into(),
                ok: true,
                output: None,
            }),
            ThreadEvent::TurnDiff(TurnDiffEvent { diff: "+a".into() }),
            ThreadEvent::TurnDiff(TurnDiffEvent {
                diff: "+a\n+b".into(),
            }),
            ThreadEvent::Text(text("a", "Hello!")),
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        ])
        .into_iter()
        .map(|mut record| {
            record.seq += 7;
            record
        })
        .collect();
        // The reply's whole text changed an early entry.
        assert_eq!(transcript.apply(&more), 2);
        assert!(transcript.pending().is_empty());
        assert_eq!(transcript.state(), Some(AgentState::Done));
        assert_eq!(
            transcript.entries(),
            [
                Entry::Prompt("fix".into()),
                Entry::Reasoning("hm".into()),
                Entry::Reply("Hello!".into()),
                Entry::Tool(Tool {
                    kind: ToolKind::Command,
                    title: "make".into(),
                    output: "ok\n".into(),
                    ok: Some(true),
                }),
                Entry::Approval(approval, Answer::Decided(AgentDecision::Allow)),
                Entry::Diff("+a\n+b".into()),
            ]
        );
        // Records it already has change nothing.
        let len = transcript.entries().len();
        assert_eq!(transcript.apply(&more), len);
        assert_eq!(transcript.entries().len(), len);
    }

    #[test]
    fn a_failed_turn_shows_why_and_items_restart_each_turn() {
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            ThreadEvent::TextDelta(text("a", "one")),
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Failed(FailedOutcome {
                    reason: "no network".into(),
                }),
            }),
            ThreadEvent::TextDelta(text("a", "two")),
        ]));
        assert_eq!(
            transcript.entries(),
            [
                Entry::Reply("one".into()),
                Entry::Notice(Tone::Error, "no network".into()),
                Entry::Reply("two".into()),
            ]
        );
    }

    /// The composer locks while a terminal has the conversation, also when
    /// the records arrive after the pane opened.
    #[test]
    fn hand_offs_say_who_has_the_conversation() {
        let terminal = muxy_protocol::SessionId::new(8);
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            ThreadEvent::Ready(muxy_protocol::ReadyEvent {
                agent_session: "s1".into(),
            }),
            ThreadEvent::TextDelta(text("a", "one")),
            ThreadEvent::HandedOff(muxy_protocol::HandedOffEvent { terminal }),
        ]));
        assert!(transcript.ready());
        assert_eq!(transcript.holder(), terminal.map(Holder::Terminal));
        assert_eq!(transcript.state(), Some(AgentState::Idle));
        transcript.apply(
            &records(vec![
                ThreadEvent::HandedOff(muxy_protocol::HandedOffEvent { terminal: None }),
                ThreadEvent::TextDelta(text("a", "two")),
            ])
            .into_iter()
            .map(|mut record| {
                record.seq += 3;
                record
            })
            .collect::<Vec<_>>(),
        );
        assert_eq!(transcript.holder(), Some(Holder::Thread));
        // The same item ID after the hand-off is a new reply.
        assert_eq!(
            transcript
                .entries()
                .iter()
                .filter(|entry| matches!(entry, Entry::Reply(_)))
                .count(),
            2
        );
    }

    #[test]
    fn the_latest_link_change_wins() {
        let issue = ThreadLink {
            label: "ATUR-11".into(),
            title: "Links".into(),
            url: "https://app.diatur.com/atur/issues/11".into(),
        };
        let mut transcript = Transcript::default();
        assert_eq!(transcript.link(Some(&issue)), Some(&issue));
        transcript.apply(&records(vec![ThreadEvent::Linked(
            muxy_protocol::LinkedEvent {
                link: Some(issue.clone()),
            },
        )]));
        assert_eq!(transcript.link(None), Some(&issue));
        transcript.apply(
            &records(vec![ThreadEvent::Linked(muxy_protocol::LinkedEvent {
                link: None,
            })])
            .into_iter()
            .map(|mut record| {
                record.seq += 1;
                record
            })
            .collect::<Vec<_>>(),
        );
        assert_eq!(transcript.link(Some(&issue)), None);
        assert_eq!(transcript.entries().len(), 2);
    }

    #[test]
    fn an_image_is_its_own_entry() {
        let image = muxy_protocol::ImageEvent {
            item: "toolu_1".to_owned(),
            hash: "ab".repeat(32),
            size: 4000,
            width: 1280,
            height: 800,
            thumbnail_size: 600,
        };
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![ThreadEvent::Image(image.clone())]));
        assert_eq!(transcript.entries(), [Entry::Image(image)]);
    }

    /// A prompt's images come before its text; an image-only prompt has no
    /// text entry; a steered prompt says so; the latest queue is kept.
    #[test]
    fn prompt_images_steers_and_the_queue() {
        let image = muxy_protocol::ImageEvent {
            item: "prompt-image-0".into(),
            hash: "ab".repeat(32),
            size: 1,
            width: 2,
            height: 2,
            thumbnail_size: 1,
        };
        let queue = muxy_protocol::QueueEvent {
            prompts: vec![muxy_protocol::QueuedPrompt {
                id: 1,
                text: "later".into(),
                images: Vec::new(),
            }],
            paused: true,
        };
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            ThreadEvent::Prompt(PromptEvent {
                text: "look".into(),
                images: vec![image.clone()],
                steer: false,
                from: None,
            }),
            ThreadEvent::Prompt(PromptEvent {
                text: String::new(),
                images: vec![image.clone()],
                steer: true,
                from: None,
            }),
            ThreadEvent::Queue(muxy_protocol::QueueEvent::default()),
            ThreadEvent::Queue(queue.clone()),
        ]));
        assert_eq!(
            transcript.entries(),
            [
                Entry::PromptImage(image.clone()),
                Entry::Prompt("look".into()),
                Entry::PromptImage(image),
                Entry::Notice(Tone::Info, "Sent into the running turn".into()),
            ]
        );
        assert_eq!(transcript.queue(), Some(&queue));
    }

    #[test]
    fn context_survives_a_report_without_it_and_empties_on_compaction() {
        use muxy_protocol::{CompactedEvent, Usage, UsageLimitEvent};
        let report = |context_tokens, context_window| {
            ThreadEvent::Usage(Usage {
                input_tokens: 10,
                cached_input_tokens: 0,
                output_tokens: 5,
                context_tokens,
                context_window,
            })
        };
        let limit = UsageLimitEvent {
            reached: true,
            used_percent: 100,
            resets_at: 1_796_010_000,
        };
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            report(45_000, 200_000),
            // A turn's total, as ACP agents and old servers report it.
            report(0, 0),
        ]));
        assert_eq!(
            transcript
                .usage()
                .map(|usage| (usage.context_tokens, usage.context_window)),
            Some((45_000, 200_000))
        );
        let mut later = records(vec![
            ThreadEvent::Compacted(CompactedEvent {
                automatic: true,
                tokens_before: 45_000,
            }),
            ThreadEvent::UsageLimit(limit),
        ]);
        for record in &mut later {
            record.seq += 2;
        }
        transcript.apply(&later);
        assert_eq!(
            transcript
                .usage()
                .map(|usage| (usage.context_tokens, usage.context_window)),
            Some((0, 200_000))
        );
        assert_eq!(
            transcript.entries(),
            [Entry::Compacted(true), Entry::Limit(limit)]
        );
    }

    /// A failed turn whose reply says the same shows it once, as the error,
    /// and the transcript knows the turn failed until the next prompt.
    #[test]
    fn a_failed_turn_shows_its_reason_once() {
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            ThreadEvent::Prompt(PromptEvent {
                text: "hi".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
            ThreadEvent::Text(ItemText {
                item: "m1".into(),
                text: "Failed to authenticate".into(),
            }),
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Failed(FailedOutcome {
                    reason: "Failed to authenticate".into(),
                }),
            }),
        ]));
        assert_eq!(
            transcript.entries(),
            [
                Entry::Prompt("hi".into()),
                Entry::Notice(Tone::Error, "Failed to authenticate".into()),
            ]
        );
        assert!(transcript.failed());
    }

    /// Thinking, tools and file changes between what the agent says form one
    /// run each, timed from their records.
    #[test]
    fn the_agents_work_folds_into_runs_between_replies() {
        let mut transcript = Transcript::default();
        let at = |seq: u64, time: u64, event| ThreadRecord { seq, time, event };
        let tool = |item: &str| {
            ThreadEvent::ToolStarted(ToolStarted {
                item: item.into(),
                kind: ToolKind::Command,
                title: "ls".into(),
                parent: None,
            })
        };
        transcript.apply(&[
            at(
                1,
                0,
                ThreadEvent::Prompt(PromptEvent {
                    text: "go".into(),
                    images: Vec::new(),
                    steer: false,
                    from: None,
                }),
            ),
            at(2, 1_000, tool("t1")),
            at(3, 2_000, tool("t2")),
            at(
                4,
                9_000,
                ThreadEvent::ToolFinished(ToolFinished {
                    item: "t1".into(),
                    ok: true,
                    output: None,
                }),
            ),
            at(
                5,
                10_000,
                ThreadEvent::Text(ItemText {
                    item: "m".into(),
                    text: "done".into(),
                }),
            ),
            at(6, 11_000, tool("t3")),
        ]);
        let first = transcript.work(1).copied().unwrap();
        assert_eq!(transcript.work(2), Some(&first));
        assert_eq!((first.first, first.last, first.steps()), (1, 2, 2));
        assert_eq!(first.seconds(), 9, "until the reply that ended it");
        assert!(!first.running);
        assert_eq!(transcript.work(3), None, "the reply isn't work");
        let second = transcript.work(4).copied().unwrap();
        assert_eq!((second.first, second.running), (4, true));
    }

    fn at(seq: u64, time: u64, event: ThreadEvent) -> ThreadRecord {
        ThreadRecord { seq, time, event }
    }

    fn started() -> ThreadEvent {
        ThreadEvent::TurnStarted(TurnStartedEvent {})
    }

    fn finished(outcome: TurnOutcome) -> ThreadEvent {
        ThreadEvent::TurnFinished(TurnFinishedEvent { outcome })
    }

    fn call(item: &str, kind: ToolKind, title: &str, parent: Option<&str>) -> ThreadEvent {
        ThreadEvent::ToolStarted(ToolStarted {
            item: item.into(),
            kind,
            title: title.into(),
            parent: parent.map(str::to_owned),
        })
    }

    fn result(item: &str) -> ThreadEvent {
        ThreadEvent::ToolFinished(ToolFinished {
            item: item.into(),
            ok: true,
            output: None,
        })
    }

    #[test]
    fn durations_read_as_a_person_would_say_them() {
        assert_eq!(duration(0), "less than a second");
        assert_eq!(duration(1), "1s");
        assert_eq!(duration(45), "45s");
        assert_eq!(duration(59), "59s");
        assert_eq!(duration(60), "1m 0s");
        assert_eq!(duration(130), "2m 10s");
        assert_eq!(duration(3599), "59m 59s");
        assert_eq!(duration(3780), "1h 3m");
        assert_eq!(duration(7200), "2h 0m");
    }

    /// A subagent's tool calls sit in its row, not at the top level, and
    /// do not make work steps of their own.
    #[test]
    fn a_subagents_tool_calls_fold_into_its_row() {
        let mut transcript = Transcript::default();
        transcript.apply(&[
            at(1, 0, started()),
            at(2, 1_000, call("task", ToolKind::Subagent, "Explore", None)),
            at(3, 2_000, call("r1", ToolKind::Read, "a.rs", Some("task"))),
            at(
                4,
                3_000,
                call("r2", ToolKind::Search, "fn main", Some("task")),
            ),
            at(5, 4_000, result("r1")),
            at(
                6,
                5_000,
                ThreadEvent::FilesChanged(muxy_protocol::FilesChanged {
                    item: "r2".into(),
                    changes: Vec::new(),
                }),
            ),
            at(7, 6_000, result("task")),
        ]);
        let entries = transcript.entries();
        assert!(
            matches!(&entries[0], Entry::Tool(tool) if tool.kind == ToolKind::Subagent && tool.ok == Some(true))
        );
        assert!(
            matches!(&entries[1], Entry::Tool(tool) if tool.title == "a.rs" && tool.ok == Some(true))
        );
        assert_eq!(transcript.parent(0), None);
        assert_eq!(transcript.parent(1), Some(0));
        assert_eq!(transcript.parent(2), Some(0));
        assert_eq!(transcript.parent(3), Some(0), "a child's file changes too");
        assert_eq!(
            transcript.subagent(0),
            Some(&Subagent { last: 3, calls: 2 })
        );
        let work = transcript.work(0).copied().unwrap();
        assert_eq!(work.steps(), 1, "only the subagent's call is a step");
        assert_eq!(work.seconds(), 6, "its children keep the run going");
        assert_eq!(transcript.work(1), None);
    }

    #[test]
    fn a_call_naming_an_unknown_parent_stays_at_the_top_level() {
        let mut transcript = Transcript::default();
        transcript.apply(&[at(1, 0, call("c", ToolKind::Read, "a.rs", Some("gone")))]);
        assert_eq!(transcript.parent(0), None);
        assert_eq!(transcript.subagent(0), None);
    }

    #[test]
    fn a_turns_work_is_timed_from_its_start() {
        let mut transcript = Transcript::default();
        transcript.apply(&[
            at(1, 10_000, started()),
            // It thought for a while before the first tool.
            at(2, 22_000, call("t", ToolKind::Command, "ls", None)),
            at(3, 140_000, result("t")),
            at(4, 141_000, finished(TurnOutcome::Completed)),
        ]);
        let work = transcript.work(0).copied().unwrap();
        assert_eq!(work.seconds(), 131, "from the turn start to its end");
        assert_eq!(duration(work.seconds()), "2m 11s");
        // The work row says it, so no divider follows.
        assert_eq!(transcript.entries().len(), 1);
    }

    #[test]
    fn a_turn_without_work_ends_with_a_worked_divider_unless_it_was_quick() {
        let mut transcript = Transcript::default();
        let reply = |text: &str| {
            ThreadEvent::Text(ItemText {
                item: "m".into(),
                text: text.into(),
            })
        };
        transcript.apply(&[
            at(1, 0, started()),
            at(2, 1_000, reply("hi")),
            at(3, 2_000, finished(TurnOutcome::Completed)),
            at(4, 10_000, started()),
            at(5, 70_000, reply("long answer")),
            at(6, 70_500, finished(TurnOutcome::Completed)),
        ]);
        assert_eq!(
            transcript.entries(),
            [
                Entry::Reply("hi".into()),
                Entry::Reply("long answer".into()),
                Entry::Worked(60),
            ]
        );
    }

    #[test]
    fn stopping_a_turn_says_how_long_it_ran() {
        let mut transcript = Transcript::default();
        transcript.apply(&[
            at(1, 5_000, started()),
            at(2, 20_000, call("t", ToolKind::Command, "sleep", None)),
            at(3, 45_000, finished(TurnOutcome::Interrupted)),
            // Records that begin mid-turn have no start to count from.
            at(4, 50_000, finished(TurnOutcome::Interrupted)),
        ]);
        assert_eq!(
            transcript.entries()[1..],
            [
                Entry::Notice(Tone::Info, "You stopped".into()),
                Entry::Notice(Tone::Info, "Interrupted".into()),
            ]
        );
        assert_eq!(transcript.work(0).copied().unwrap().seconds(), 40);
    }

    #[test]
    fn stopping_a_quiet_turn_says_how_long_it_ran() {
        let mut transcript = Transcript::default();
        transcript.apply(&[
            at(1, 5_000, started()),
            at(2, 45_000, finished(TurnOutcome::Interrupted)),
        ]);
        assert_eq!(
            transcript.entries(),
            [Entry::Notice(Tone::Info, "You stopped after 40s".into())]
        );
    }

    #[test]
    fn the_agent_exiting_ends_the_open_work_run() {
        let mut transcript = Transcript::default();
        transcript.apply(&[
            at(1, 0, started()),
            at(2, 1_000, call("t", ToolKind::Command, "ls", None)),
            at(3, 9_000, ThreadEvent::Exited(ExitedEvent { code: Some(1) })),
        ]);
        let work = transcript.work(0).copied().unwrap();
        assert!(!work.running);
        assert_eq!(work.seconds(), 9);
    }

    /// The panel's turns: one per turn with a diff, its latest diff kept in
    /// place, named by its number and the prompt that began it.
    #[test]
    fn turns_with_diffs_are_kept_for_the_panel() {
        let prompt = |text: &str, steer| {
            ThreadEvent::Prompt(PromptEvent {
                text: text.into(),
                images: Vec::new(),
                steer,
                from: None,
            })
        };
        let diff = |text: &str| ThreadEvent::TurnDiff(TurnDiffEvent { diff: text.into() });
        let done = || {
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            })
        };
        let started = || ThreadEvent::TurnStarted(TurnStartedEvent {});
        let mut transcript = Transcript::default();
        let records: Vec<ThreadRecord> = [
            // A turn without changes still counts as a turn.
            prompt("look around", false),
            started(),
            done(),
            prompt("fix the parser", false),
            started(),
            // A steer is not what began the turn.
            prompt("also the lexer", true),
            diff("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b"),
            diff("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+c"),
            done(),
            prompt("again", false),
            started(),
            diff("--- a/y\n+++ b/y\n@@ -1 +1 @@\n-a\n+b"),
            done(),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, event)| ThreadRecord {
            seq: index as u64 + 1,
            time: 0,
            event,
        })
        .collect();
        transcript.apply(&records);
        let turns = transcript.turns();
        assert_eq!(turns.len(), 2);
        assert_eq!(
            (turns[0].number, turns[0].hint.as_str()),
            (2, "fix the parser")
        );
        assert_eq!((turns[1].number, turns[1].hint.as_str()), (3, "again"));
        // The turn's later diff replaced the first one, and began at its record.
        assert!(turns[0].diff.ends_with("+c"));
        assert_eq!(turns[0].seq, 7);
        assert_eq!(turns[0].files()[0].path, "x");
        assert_eq!(
            transcript.turn_of(turns[1].entry).map(|turn| turn.number),
            Some(3)
        );
        assert!(transcript.turn_of(0).is_none());

        // Records that begin mid-turn, from a history cut short, still make a turn.
        let mut cut = Transcript::default();
        cut.apply(&[ThreadRecord {
            seq: 9,
            time: 0,
            event: diff("--- a/z\n+++ b/z\n@@ -1 +1 @@\n-a\n+b"),
        }]);
        assert_eq!(cut.turns().len(), 1);
        assert_eq!(cut.turns()[0].number, 1);
    }

    fn edit(item: &str, path: &str, line: &str) -> ThreadEvent {
        ThreadEvent::FilesChanged(muxy_protocol::FilesChanged {
            item: item.into(),
            changes: vec![FileChange {
                path: path.into(),
                kind: muxy_protocol::FileChangeKind::Update,
                diff: Some(format!(
                    "--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,1 @@\n-old\n+{line}\n"
                )),
            }],
        })
    }

    fn claude_turn(middle: Vec<ThreadEvent>) -> Vec<ThreadRecord> {
        let mut events = vec![
            ThreadEvent::Prompt(PromptEvent {
                text: "fix it".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
        ];
        events.extend(middle);
        events.push(ThreadEvent::TurnFinished(TurnFinishedEvent {
            outcome: TurnOutcome::Completed,
        }));
        records(events)
    }

    /// Claude Code sends the diffs of each edit, and no diff of the turn.
    #[test]
    fn file_diffs_without_a_turn_diff_build_the_panel_turn() {
        let mut transcript = Transcript::default();
        transcript.apply(&claude_turn(vec![
            edit("e1", "a.rs", "x"),
            edit("e2", "b.rs", "y"),
        ]));
        let turns = transcript.turns();
        assert_eq!(turns.len(), 1);
        let files: Vec<_> = turns[0]
            .files()
            .iter()
            .map(|file| (file.path.as_str(), file.added, file.removed))
            .collect();
        assert_eq!(files, [("a.rs", 1, 1), ("b.rs", 1, 1)]);
        assert_eq!((turns[0].number, turns[0].hint.as_str()), (1, "fix it"));
        // Named by the first record that gave a diff, shown at its entry.
        assert_eq!(turns[0].seq, 3);
        assert!(matches!(
            transcript.entries()[turns[0].entry],
            Entry::Files(_)
        ));
        assert!(transcript.turn_of(turns[0].entry).is_some());
    }

    #[test]
    fn two_edits_of_one_file_are_one_file_with_both_hunks() {
        let mut transcript = Transcript::default();
        transcript.apply(&claude_turn(vec![
            edit("e1", "a.rs", "x"),
            edit("e2", "a.rs", "y"),
        ]));
        let files = transcript.turns()[0].files();
        assert_eq!(files.len(), 1);
        assert_eq!(
            (files[0].hunks.len(), files[0].added, files[0].removed),
            (2, 2, 2)
        );
    }

    #[test]
    fn a_turn_diff_replaces_the_one_built_from_files() {
        let mut transcript = Transcript::default();
        transcript.apply(&claude_turn(vec![
            edit("e1", "a.rs", "x"),
            ThreadEvent::TurnDiff(TurnDiffEvent {
                diff: "--- a/z\n+++ b/z\n@@ -1 +1 @@\n-a\n+b\n".into(),
            }),
            // After the turn's own diff, file diffs add nothing.
            edit("e2", "c.rs", "q"),
        ]));
        let turns = transcript.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].files().len(), 1);
        assert_eq!(turns[0].files()[0].path, "z");
        assert_eq!(turns[0].hint, "fix it");
        assert!(matches!(
            transcript.entries()[turns[0].entry],
            Entry::Diff(_)
        ));
        // The built turn's seq (its first edit's record) still names it.
        assert_eq!(turns[0].seq, 3);
    }

    #[test]
    fn a_later_turn_without_a_prompt_does_not_take_an_old_hint() {
        let mut transcript = Transcript::default();
        let finish = || {
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            })
        };
        let first = records(vec![
            ThreadEvent::Prompt(PromptEvent {
                text: "fix it".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
            edit("e1", "a.rs", "x"),
            finish(),
            // A second turn that no prompt of this history began.
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
            edit("e2", "b.rs", "y"),
            finish(),
        ]);
        transcript.apply(&first);
        let turns = transcript.turns();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].hint, "");
    }

    #[test]
    fn diffs_that_name_no_file_build_no_turn() {
        let mut transcript = Transcript::default();
        transcript.apply(&claude_turn(vec![ThreadEvent::FilesChanged(
            muxy_protocol::FilesChanged {
                item: "e".into(),
                changes: vec![FileChange {
                    path: "a".into(),
                    kind: muxy_protocol::FileChangeKind::Add,
                    diff: Some("hi\n".into()),
                }],
            },
        )]));
        assert!(transcript.turns().is_empty());
    }

    fn prompt_from(
        text: &str,
        images: usize,
        from: Option<muxy_protocol::PromptFrom>,
    ) -> ThreadEvent {
        ThreadEvent::Prompt(PromptEvent {
            text: text.into(),
            images: (0..images)
                .map(|n| muxy_protocol::ImageEvent {
                    item: format!("i{n}"),
                    hash: format!("h{n}"),
                    size: 1,
                    width: 1,
                    height: 1,
                    thumbnail_size: 1,
                })
                .collect(),
            steer: false,
            from,
        })
    }

    fn from_thread() -> muxy_protocol::PromptFrom {
        muxy_protocol::PromptFrom {
            origin: muxy_protocol::PromptOrigin::Message,
            threads: vec![muxy_protocol::PromptSource {
                session: muxy_protocol::SessionId::new(7).expect("session"),
                title: "Other".into(),
                report: 0,
            }],
        }
    }

    #[test]
    fn a_message_from_another_thread_carries_its_sender_instead_of_a_notice() {
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            prompt_from("mine", 0, None),
            prompt_from("theirs", 0, Some(from_thread())),
        ]));
        let entries = transcript.entries();
        assert_eq!(entries.len(), 2, "no extra line for the sender");
        assert_eq!(transcript.sender(0), None);
        let sender = transcript.sender(1).expect("sender");
        assert_eq!(sender.threads[0].title, "Other");
        assert_eq!(entries[1], Entry::Prompt("theirs".into()));
    }

    #[test]
    fn a_message_of_images_only_has_no_bubble_so_its_sender_stays_a_line() {
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![prompt_from("", 1, Some(from_thread()))]));
        assert!(matches!(
            transcript.entries(),
            [Entry::Notice(Tone::Info, _), Entry::PromptImage(_)]
        ));
        assert_eq!(transcript.sender(0), None);
    }

    #[test]
    fn a_usage_limit_that_stands_shows_once_until_the_user_writes_again() {
        use muxy_protocol::UsageLimitEvent;
        let limit = |reached, used_percent, resets_at| {
            ThreadEvent::UsageLimit(UsageLimitEvent {
                reached,
                used_percent,
                resets_at,
            })
        };
        let mut transcript = Transcript::default();
        transcript.apply(&records(vec![
            prompt_from("go", 0, None),
            limit(false, 80, 0),
            limit(false, 80, 0),
            limit(false, 90, 0),
            limit(true, 100, 5_000),
            limit(true, 100, 5_000),
            // Reached, with no time to add to the one above.
            limit(true, 0, 0),
        ]));
        let limits = transcript
            .entries()
            .iter()
            .filter(|entry| matches!(entry, Entry::Limit(_)))
            .count();
        assert_eq!(limits, 3, "80%, 90%, reached");
        transcript.apply(&[ThreadRecord {
            seq: 100,
            time: 0,
            event: prompt_from("again", 0, None),
        }]);
        transcript.apply(&[ThreadRecord {
            seq: 101,
            time: 0,
            event: limit(true, 100, 5_000),
        }]);
        assert!(matches!(transcript.entries().last(), Some(Entry::Limit(_))));
    }
}
