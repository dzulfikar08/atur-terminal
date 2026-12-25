//! What an agent does from inside its thread through Atur's own tools: start
//! and prompt other threads, and hear back from the ones it delegated to.
//! See "Atur's tools for agents" in `docs/tech/agent-threads.md`.
//!
//! The requests name the thread that asks ([`crate::AgentRequest::AsThread`])
//! so the server can hold it to its own access. The name comes from the
//! environment the server gave the agent, never from the agent.

use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::wire::cbor::open_enum;
use crate::{AgentState, ErrorCode, OperationId, ProjectId, SessionId, WorktreeAction};

/// What the tools' MCP server is called in the agent's configuration.
pub const AGENT_TOOLS_SERVER: &str = "atur-terminal";
/// The tools that change nothing but the thread itself (its title, the pull
/// requests it links and watches): agents run them without asking.
pub const AGENT_TOOLS_ALLOWED: [&str; 10] = [
    "list_projects",
    "list_threads",
    "read_thread",
    "wait_threads",
    "rename_thread",
    "pull_request_list",
    "pull_request_read",
    "ci_logs",
    "pull_request_link",
    "pull_request_watch",
];
/// The tools that change GitHub or push: they ask every time in a thread
/// with less than full access, never "for this thread".
pub const AGENT_TOOLS_ASKED: [&str; 5] = [
    "pull_request_create",
    "pull_request_update",
    "pull_request_comment",
    "pull_request_merge",
    "ci_rerun",
];
/// Names the thread an agent's tools act for, in hexadecimal.
pub const AGENT_TOOLS_THREAD_VARIABLE: &str = "ATUR_TERM_THREAD_ID";
/// The socket of the server the tools talk to.
pub const AGENT_TOOLS_SOCKET_VARIABLE: &str = "ATUR_TERM_SOCKET";

/// How deep threads may start threads: a thread the user started is at 0,
/// and one at this depth starts none.
pub const MAX_THREAD_DEPTH: u8 = 2;
/// How many threads may work at the same time below one thread the user
/// started, on all levels together.
pub const MAX_WORKING_BELOW: usize = 8;
/// How many turns tasks and messages from other threads may start in a thread
/// before the user has to say that it may go on ([`HeldReason::Turns`]).
pub const MAX_TURNS_FROM_THREADS: u32 = 50;
/// How many turns the reports of its children may start before that: enough
/// for a long unattended run, but not for one that never ends.
pub const MAX_TURNS_FROM_REPORTS: u32 = 500;
/// The most threads one [`ThreadCall::Status`] asks about.
pub const MAX_STATUS_THREADS: usize = 32;
/// The longest text of a [`ThreadReport`].
pub const MAX_REPORT_TEXT: usize = 8 * 1024;

/// What a thread's agent asks the server for ([`crate::AgentRequest::AsThread`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum ThreadCall {
    /// Starts a thread with the caller's agent and access. Answered with
    /// [`crate::AgentReply::Started`].
    #[n(0)]
    Start(#[n(0)] Box<StartFromThread>),
    /// Prompts another thread whose access is not above the caller's.
    /// Answered with [`crate::AgentReply::Accepted`].
    #[n(1)]
    Send {
        #[n(0)]
        to: SessionId,
        #[n(1)]
        text: String,
        /// Into the running turn instead of the queue.
        #[n(2)]
        steer: bool,
    },
    /// Stops the turn of a thread the caller delegated to, which then sends
    /// no report. Answered with [`crate::AgentReply::Accepted`].
    #[n(2)]
    Stop {
        #[n(0)]
        child: SessionId,
        /// Also ends its background work and drops its queued prompts.
        #[n(1)]
        cancel: bool,
    },
    /// How threads stand. Answered with [`crate::AgentReply::Statuses`], in
    /// the same order.
    #[n(3)]
    Status {
        #[n(0)]
        threads: Vec<SessionId>,
        /// Answers with reports, and takes those of the caller's children:
        /// they are not sent to the caller as a prompt when its turn
        /// completes. Without it `reports` stays empty.
        #[n(1)]
        take: bool,
    },
    /// The thread's own pull requests, and those of its repository. Reading
    /// is fine in plan mode; changing is not.
    #[n(4)]
    PullRequest(#[n(0)] crate::PullRequestCall),
}

/// A thread another thread starts ([`ThreadCall::Start`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct StartFromThread {
    /// The caller's when `None`.
    #[n(0)]
    pub project: Option<ProjectId>,
    #[n(1)]
    pub operation: OperationId,
    #[n(2)]
    pub prompt: String,
    /// The prompt's first line when `None`.
    #[n(3)]
    pub title: Option<String>,
    /// The caller's model when `None`.
    #[n(4)]
    pub model: Option<String>,
    /// The caller's effort when neither this nor `model` is set.
    #[n(5)]
    pub effort: Option<String>,
    /// Runs in a new worktree this makes under `project`, which must be set.
    /// Always [`WorktreeAction::Create`]; a base of `HEAD` is the commit the
    /// caller's folder is at when the caller works in the same repository.
    #[n(6)]
    pub worktree: Option<WorktreeAction>,
    /// The caller's child: it reports back when it is done.
    #[n(7)]
    pub child: bool,
}

/// A thread by its ID and its title at the time.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadRef {
    #[n(0)]
    pub session: SessionId,
    #[n(1)]
    pub title: String,
}

/// The threads around a thread ([`crate::ThreadInfo::family`]).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadFamily {
    /// The thread that delegated to this one.
    #[n(0)]
    pub parent: Option<ThreadRef>,
    /// The threads this one delegated to, in no particular order. Later ones
    /// arrive as [`crate::ThreadEvent::Delegated`].
    #[n(1)]
    pub children: Vec<ThreadRef>,
}

open_enum! {
    /// What a prompt that another thread sent is.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum PromptOrigin {
        /// The first prompt of a thread another thread started.
        Task = 0,
        /// A message from another thread's agent.
        Message = 1,
        /// How threads this one delegated to ended.
        Report = 2,
        /// News of pull requests the thread watches; its source is the
        /// thread itself, titled with the pull requests.
        PullRequest = 3,
    }
}

/// Set on a prompt no person wrote ([`crate::PromptEvent::from`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PromptFrom {
    #[n(0)]
    pub origin: PromptOrigin,
    /// Who it comes from: one thread, or the threads a report is about.
    #[n(1)]
    pub threads: Vec<PromptSource>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PromptSource {
    #[n(0)]
    pub session: SessionId,
    #[n(1)]
    pub title: String,
    /// Which of the thread's reports this is, counted from 1; 0 for anything
    /// else.
    #[n(2)]
    pub report: u32,
}

open_enum! {
    /// How a thread's work stands once it no longer goes on by itself.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum ThreadOutcome {
        Finished = 0,
        Failed = 1,
        /// Stopped by someone, or by the end of the server.
        Interrupted = 2,
        /// It waits for a person's answer.
        Waiting = 3,
        /// It never ran a turn.
        NotStarted = 4,
        /// There is no such thread any more.
        Gone = 5,
    }
}

/// How a thread's latest work ended.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadReport {
    #[n(0)]
    pub outcome: ThreadOutcome,
    /// Why it failed or what it waits for; empty otherwise.
    #[n(1)]
    pub detail: String,
    /// The agent's last reply, cut to [`MAX_REPORT_TEXT`].
    #[n(2)]
    pub reply: String,
}

/// How a thread stands ([`ThreadCall::Status`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadStatus {
    #[n(0)]
    pub thread: ThreadRef,
    #[n(1)]
    pub state: AgentState,
    /// Tasks its agent runs in the background.
    #[n(2)]
    pub background: u32,
    /// Whether it no longer goes on by itself: no turn, no queued prompt and
    /// no background work but commands left running for a while, or it waits
    /// for a person.
    #[n(3)]
    pub settled: bool,
    /// Its reports the caller hasn't had yet, oldest first, or else how its
    /// latest work ended. Empty while it works.
    #[n(4)]
    pub reports: Vec<ThreadReport>,
    /// The caller works for it, so waiting for its end would never return.
    #[n(5)]
    pub above: bool,
}

open_enum! {
    /// Why a thread takes no prompts from other threads now.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum HeldReason {
        /// The user stopped it.
        Stopped = 0,
        /// Other threads started [`MAX_TURNS_FROM_THREADS`] turns in it, or
        /// [`MAX_TURNS_FROM_REPORTS`] with reports, since the user's last
        /// prompt.
        Turns = 1,
        /// The server before this one didn't say that it stopped: it may have
        /// died, such as when the computer ran out of memory.
        ServerDied = 2,
    }
}

/// Something from other threads waits for the user, whose next prompt or
/// [`crate::AgentRequest::GoOn`] lets it in.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Held {
    #[n(0)]
    pub reason: HeldReason,
    /// How many children have reported and how many messages came.
    #[n(1)]
    pub waiting: u32,
}

/// What waits for the user in a thread changed ([`crate::ThreadEvent::Held`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct HeldEvent {
    /// `None` when nothing does any more.
    #[n(0)]
    pub held: Option<Held>,
}

impl ThreadCall {
    pub fn validate(&self) -> Result<(), ErrorCode> {
        match self {
            Self::Start(start) => start.validate(),
            Self::Send { text, .. } => super::agent::prompt(text, &[]),
            Self::Status { threads, .. }
                if threads.is_empty() || threads.len() > MAX_STATUS_THREADS =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::PullRequest(call) => call.validate(),
            Self::Stop { .. } | Self::Status { .. } => Ok(()),
        }
    }
}

impl StartFromThread {
    fn validate(&self) -> Result<(), ErrorCode> {
        super::agent::prompt(&self.prompt, &[])?;
        if let Some(title) = &self.title {
            super::agent::thread_title(title)?;
        }
        for value in [&self.model, &self.effort].into_iter().flatten() {
            super::agent::argument(value)?;
        }
        match &self.worktree {
            None => Ok(()),
            Some(WorktreeAction::Create { directory, .. }) if self.project.is_some() => {
                crate::validate_path(directory)
            }
            Some(_) => Err(ErrorCode::BadRequest),
        }
    }
}

impl PromptFrom {
    pub(crate) fn validate(&self) -> Result<(), ErrorCode> {
        if self.threads.is_empty() || self.threads.len() > MAX_STATUS_THREADS {
            return Err(ErrorCode::BadRequest);
        }
        self.threads
            .iter()
            .try_for_each(|source| title(&source.title))
    }
}

impl ThreadRef {
    pub(crate) fn validate(&self) -> Result<(), ErrorCode> {
        title(&self.title)
    }
}

impl ThreadFamily {
    pub(crate) fn validate(&self) -> Result<(), ErrorCode> {
        if self.children.len() > super::agent::MAX_LISTED_THREADS {
            return Err(ErrorCode::BadRequest);
        }
        self.parent
            .iter()
            .chain(&self.children)
            .try_for_each(ThreadRef::validate)
    }
}

/// What a [`crate::AgentReply::Statuses`] may carry.
pub(crate) fn validate_statuses(statuses: &[ThreadStatus]) -> Result<(), ErrorCode> {
    if statuses.len() > MAX_STATUS_THREADS
        || statuses.iter().any(|status| {
            status.thread.validate().is_err()
                || status.reports.iter().any(|report| {
                    report.detail.len() > MAX_REPORT_TEXT || report.reply.len() > MAX_REPORT_TEXT
                })
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

fn title(title: &str) -> Result<(), ErrorCode> {
    if title.len() > super::agent::MAX_LINK_TITLE {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}
