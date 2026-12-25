//! The events every adapter reports, whichever agent runs.

/// Something that happened in an agent thread.
///
/// Item IDs are the agent's own and only group the events of one message or
/// tool call; they are unique within a thread.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadEvent {
    /// The agent's session exists. `session_id` resumes it later, also from a
    /// terminal (`claude --resume`, `codex resume`).
    Ready { session_id: String },
    /// The agent started working on a prompt.
    TurnStarted,
    /// The turn that starts next answers no prompt given with
    /// [`crate::Adapter::submit`]: Claude Code took up the result of a
    /// background task, or a steer that came too late for its turn.
    Unprompted,
    /// Part of the agent's reply.
    TextDelta { item: String, delta: String },
    /// The agent's whole reply of one item, when the agent reports it.
    Text { item: String, text: String },
    /// Part of the agent's visible reasoning summary.
    ReasoningDelta { item: String, delta: String },
    /// The agent started a tool call.
    ToolStarted {
        item: String,
        kind: ToolKind,
        /// A short label, such as the command line or the file name.
        title: String,
        /// The subagent tool call this one runs inside; `None` for the
        /// agent's own.
        parent: Option<String>,
    },
    /// Output a running tool printed.
    ToolOutput { item: String, delta: String },
    /// A tool call ended.
    ToolFinished {
        item: String,
        ok: bool,
        output: Option<String>,
    },
    /// Files a tool call changed.
    FilesChanged {
        item: String,
        changes: Vec<FileChange>,
    },
    /// The agent's own diff of everything the turn changed so far.
    TurnDiff { diff: String },
    /// An image the agent saw or showed, such as a screenshot a tool read.
    Image { item: String, image: Image },
    /// The agent waits for the user to allow or deny a tool call.
    ApprovalRequested(Approval),
    /// An approval no longer waits for an answer: the agent withdrew it, or
    /// the turn ended or was interrupted.
    ApprovalResolved(ApprovalId),
    /// The agent waits for the user to answer questions.
    QuestionRequested(QuestionPrompt),
    /// A question no longer waits for an answer: the agent withdrew it, or
    /// the turn ended or was interrupted.
    QuestionResolved(QuestionId),
    /// The agent proposes a plan in plan mode instead of carrying it out;
    /// `text` is the whole plan in Markdown.
    PlanProposed { item: String, text: String },
    /// Token counts so far.
    Usage(Usage),
    /// The agent shortened the conversation to make room in its context.
    Compacted(Compaction),
    /// The agent's usage limit is near or reached.
    UsageLimit(UsageLimit),
    /// The agent named the thread.
    Title(String),
    /// Something went wrong that does not end the turn.
    Warning(String),
    /// Names the end of the turn that is about to finish, so a later start
    /// can continue from exactly there (`AgentSpec::resume_at`). Reported
    /// right before `TurnFinished`, and only for a completed turn whose end
    /// the agent can name: Claude Code's last assistant message when it is
    /// not a tool call, Codex's turn ID. The token is the agent's own and
    /// means nothing to anyone else.
    Checkpoint { token: String },
    /// The agent finished the prompt. Every `TurnStarted` gets exactly one,
    /// and a prompt that could not start gets both.
    TurnFinished(TurnOutcome),
    /// What the agent runs in the background changed: everything that runs
    /// now, oldest first. The tasks outlive the turn that started them, and
    /// the agent starts a turn of its own when one ends. None is known to
    /// run after `Exited`, which this does not repeat.
    Background(Vec<BackgroundTask>),
    /// The commands and skills the agent offers, such as Claude Code's
    /// `/review`; reported when the agent starts.
    Commands(Vec<crate::AgentCommand>),
    /// The agent's process ended. Nothing follows.
    Exited { code: Option<i32> },
}

/// A command, a subagent or a watch the agent runs in the background.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackgroundTask {
    /// The agent's own ID for it.
    pub id: String,
    pub kind: ToolKind,
    /// What it does, in a few words.
    pub title: String,
}

/// An image in a thread, as the agent reported it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Image {
    /// The image's bytes and their MIME type, such as `image/png`.
    Bytes { mime: String, data: Vec<u8> },
    /// A file on the agent's machine the agent viewed; the caller reads it.
    File { path: String },
}

/// What kind of work a tool call does, for its icon and for approval wording.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolKind {
    Command,
    Edit,
    Read,
    Search,
    Fetch,
    Mcp,
    /// A call that runs a subagent, such as Claude Code's `Task`.
    Subagent,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    /// A unified diff when the agent reports one.
    pub diff: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChangeKind {
    Add,
    Update,
    Delete,
}

/// Identifies one pending approval within an agent run.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ApprovalId(pub String);

#[derive(Clone, Debug, PartialEq)]
pub struct Approval {
    pub id: ApprovalId,
    pub kind: ToolKind,
    /// What the agent wants to do, such as the command line.
    pub title: String,
    /// The tool call this approval belongs to, when the agent says.
    pub item: Option<String>,
    /// Whether the agent offers to remember the answer for the session.
    pub can_allow_for_session: bool,
}

/// The user's answer to an [`Approval`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Allow,
    /// Allow, and stop asking about the same thing in this session.
    AllowForSession,
    /// Deny, and let the agent carry on.
    Deny,
    /// Deny and stop the turn.
    DenyAndStop,
}

/// Identifies one pending question within an agent run.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct QuestionId(pub String);

/// Questions the agent asks the user, such as Claude Code's
/// `AskUserQuestion` tool or Codex's `request_user_input`.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionPrompt {
    pub id: QuestionId,
    /// The tool call this belongs to, when the agent says.
    pub item: Option<String>,
    pub questions: Vec<Question>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Question {
    /// A short label.
    pub header: String,
    pub text: String,
    /// The answers the agent suggests; empty for a question of text only.
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
    /// The user may type an answer of their own.
    pub allow_text: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

/// The user's answer to one [`Question`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QuestionAnswer {
    /// The labels of the options chosen.
    pub selected: Vec<String>,
    /// What the user typed.
    pub text: Option<String>,
}

impl QuestionAnswer {
    /// The labels chosen, then the typed text, without blanks.
    pub fn parts(&self) -> Vec<&str> {
        self.selected
            .iter()
            .map(String::as_str)
            .chain(self.text.as_deref())
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// The tokens the conversation takes up in the model's context now; 0
    /// when the agent does not say.
    pub context_tokens: u64,
    /// The size of the model's context in tokens; 0 when unknown.
    pub context_window: u64,
}

/// The agent compacted the conversation's context.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Compaction {
    /// The agent did it on its own because the context was full, not on
    /// the user's request.
    pub automatic: bool,
    /// The tokens the context held before; 0 when the agent does not say.
    pub tokens_before: u64,
}

/// A usage limit that is close or reached. Agents report limits all the
/// time; only these states are events.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageLimit {
    /// The limit is reached: the agent cannot go on until it resets.
    pub reached: bool,
    /// How much of the limit is used, 0 to 100; 0 when the agent does not
    /// say.
    pub used_percent: u8,
    /// When the limit resets, in Unix seconds; 0 when the agent does not say.
    pub resets_at: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed(String),
}
