//! Agent threads: sessions that drive a coding agent through its structured
//! protocol instead of a terminal. See `docs/tech/agent-threads.md`.
//!
//! A thread is a session of its project, so it is listed, closed and
//! reported in AI activity like a terminal. [`ProjectSession::thread`] tells
//! them apart. Its events travel on a channel opened with
//! [`AgentRequest::Open`], as [`crate::Message::ThreadRecords`], and older
//! records are paged with [`AgentRequest::History`].
//!
//! [`ThreadEvent`] and [`TurnOutcome`] are open: a build skips variants it
//! doesn't know, so newer servers can report new kinds of events. Every
//! event's value is a struct, so it can gain fields too.
//!
//! A record can't pass [`MAX_EVENT_TEXT`] per text, so the server packs records
//! into messages and pages by their encoded size as well as their count.
//!
//! [`ProjectSession::thread`]: crate::ProjectSession::thread

use minicbor::decode::Error as DecodeError;
use minicbor::encode::{Error as EncodeError, Write};
use minicbor::{Decode, Decoder, Encode, Encoder};
use serde::{Deserialize, Serialize};

use crate::wire::cbor::open::{self, Variant};
use crate::wire::cbor::open_enum;
use crate::{AgentProvider, AgentState, ChannelId, ErrorCode, ServerPath, SessionId, SessionInfo};

/// The longest prompt a client may send.
pub const MAX_PROMPT: usize = 1024 * 1024;
/// The longest model name, agent session ID or approval ID.
pub const MAX_AGENT_NAME: usize = 1024;
/// The most records in one message or history page.
pub const MAX_THREAD_RECORDS: usize = 512;
/// The longest text in one event, such as a command's output or a diff.
/// Longer text is cut with [`truncate_event_text`].
pub const MAX_EVENT_TEXT: usize = 256 * 1024;
/// The most agents a server lists.
pub const MAX_AGENTS: usize = 64;
/// The longest label of a [`ThreadLink`], such as an issue key.
pub const MAX_LINK_LABEL: usize = 64;
/// The longest title of a [`ThreadLink`].
pub const MAX_LINK_TITLE: usize = 512;
/// The longest URL of a [`ThreadLink`].
pub const MAX_LINK_URL: usize = 2048;
/// The longest label of a [`ThreadOrigin`], such as an automation's name.
pub const MAX_ORIGIN_LABEL: usize = 200;
/// The most bytes one [`AgentReply::Blob`] carries.
pub const MAX_BLOB_CHUNK: usize = 1024 * 1024;
/// The most conversations one [`AgentReply::Imports`] lists.
pub const MAX_IMPORTS: usize = 500;
/// The most models one [`AgentOption`] lists.
pub const MAX_AGENT_MODELS: usize = 64;
/// The most images one prompt carries.
pub const MAX_PROMPT_IMAGES: usize = 8;
/// The most bytes a prompt's images carry together, so a prompt fits in one
/// frame.
pub const MAX_PROMPT_IMAGE_BYTES: usize = 12 * 1024 * 1024;
/// The image types a prompt may carry.
pub const PROMPT_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// The most reasoning efforts one [`AgentModel`] offers.
pub const MAX_MODEL_EFFORTS: usize = 16;
/// The most threads one [`AgentReply::Threads`] lists.
pub const MAX_LISTED_THREADS: usize = 2000;
/// The most questions one [`QuestionRequest`] asks.
pub const MAX_QUESTIONS: usize = 16;
/// The most options one [`Question`] offers.
pub const MAX_QUESTION_OPTIONS: usize = 64;
/// The longest header, question, option label or option description of a
/// [`QuestionRequest`], and the longest answer.
pub const MAX_QUESTION_TEXT: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum AgentRequest {
    /// The agents this server can start. Answered with [`AgentReply::Agents`].
    #[n(0)]
    ListAgents,
    /// Starts a thread as a new session of the project. Answered with
    /// [`AgentReply::Started`].
    #[n(1)]
    Start(#[n(0)] StartThread),
    /// Opens a thread's event channel. Answered with [`AgentReply::Opened`];
    /// `Detach` with its channel closes it.
    #[n(2)]
    Open {
        #[n(0)]
        session: SessionId,
        /// How many of the latest records to include.
        #[n(1)]
        recent: u16,
        /// The last record the client already has, after a reconnect: the
        /// reply then holds the records after it instead of the latest ones,
        /// and the rest follow on the channel.
        #[n(2)]
        after: Option<u64>,
    },
    /// Records before `before`, newest last. Answered with
    /// [`AgentReply::History`].
    #[n(3)]
    History {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        before: u64,
        #[n(2)]
        max: u16,
    },
    /// A prompt for the agent. It runs after the current turn if one runs.
    #[n(4)]
    Prompt {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        text: String,
        /// Shown to the agent before the text.
        #[n(2)]
        #[cbor(default)]
        #[serde(default)]
        images: Vec<PromptImage>,
        /// Into the running turn, where the agent reads it during the turn
        /// or else stops the turn for it; without `steer` a prompt sent
        /// while a turn runs waits in the thread's queue
        /// ([`ThreadEvent::Queue`]).
        #[n(3)]
        #[cbor(default)]
        #[serde(default)]
        steer: bool,
    },
    /// Stops the running turn and the prompts waiting for it.
    #[n(5)]
    Interrupt(#[n(0)] SessionId),
    /// Answers an approval the thread is waiting for.
    #[n(6)]
    Answer {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        approval: String,
        #[n(2)]
        decision: AgentDecision,
    },
    /// Answers a question the thread is waiting for
    /// ([`ThreadEvent::QuestionRequested`]): one [`QuestionAnswer`] per
    /// question in order, or `None` to decline. Answered with
    /// [`AgentReply::Accepted`]; open channels learn of it as
    /// [`ThreadEvent::QuestionResolved`].
    #[n(18)]
    AnswerQuestion {
        #[n(0)]
        session: SessionId,
        /// [`QuestionRequest::id`].
        #[n(1)]
        question: String,
        #[n(2)]
        answers: Option<Vec<QuestionAnswer>>,
    },
    /// Hands a thread to a terminal: the server stops the thread's agent and
    /// starts a terminal session in the thread's project that continues the
    /// same agent session in the agent's own interface (`claude --resume`,
    /// `codex resume`). Answered with [`AgentReply::Started`] and the
    /// terminal's session. Until [`AgentRequest::FromTerminal`] takes it
    /// back, the thread refuses prompts and [`ThreadInfo::terminal`] names
    /// the terminal.
    #[n(7)]
    OpenInTerminal(#[n(0)] SessionId),
    /// Continues a terminal's agent as a thread, ending the terminal: a
    /// thread's own terminal (see [`AgentRequest::OpenInTerminal`]) goes back
    /// to its thread; a terminal running Claude Code or Codex becomes a new
    /// thread that resumes the agent's session. Answered with
    /// [`AgentReply::Started`] and the thread's session.
    #[n(8)]
    FromTerminal(#[n(0)] SessionId),
    /// Links a thread to something outside it, such as the issue it works
    /// on, or removes the link with `None`. Answered with
    /// [`AgentReply::Accepted`]; open channels learn of it as
    /// [`ThreadEvent::Linked`].
    #[n(9)]
    SetLink {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        link: Option<ThreadLink>,
    },
    /// Reads an image a record of the thread refers to
    /// ([`ThreadEvent::Image`]), or its thumbnail, from `offset`: up to
    /// [`MAX_BLOB_CHUNK`] bytes per reply, as [`AgentReply::Blob`]. Images
    /// are WebP. Only images of `session` can be read.
    #[n(10)]
    Blob {
        #[n(0)]
        session: SessionId,
        /// [`ImageEvent::hash`].
        #[n(1)]
        hash: String,
        #[n(2)]
        thumbnail: bool,
        #[n(3)]
        offset: u64,
    },
    /// Conversations of another app on the server's computer that a thread
    /// can continue, newest first: T3 Code's. Answered with
    /// [`AgentReply::Imports`], empty when there is no such app.
    #[n(11)]
    ListImports,
    /// Continues one of [`AgentRequest::ListImports`]'s conversations as a
    /// thread that resumes the same agent session, with the earlier messages
    /// as its history. One already continued answers with its thread.
    /// Answered with [`AgentReply::Started`].
    #[n(12)]
    Import(#[n(0)] ImportThread),
    /// Continues everything of another app at once (T3 Code's): adds its
    /// projects the server lacks, with their names and icons, and continues
    /// each conversation that is neither running there, archived, nor
    /// continued already. Its threads' agents start at their first prompt.
    /// Answered with [`AgentReply::ImportedAll`].
    #[n(13)]
    ImportAll,
    /// Every thread of every project, most recently active first, at most
    /// [`MAX_LISTED_THREADS`]. Answered with [`AgentReply::Threads`].
    #[n(14)]
    ListThreads,
    /// Sets the model, reasoning effort, fast mode and access a thread's
    /// agent uses from its next turn on. Answered with
    /// [`AgentReply::Accepted`]; open channels learn of it as
    /// [`ThreadEvent::Configured`].
    #[n(15)]
    Configure {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        settings: ThreadSettings,
    },
    /// Files of the thread's folder whose path matches `query`, best first,
    /// for mentioning one as `@path`. Answered with [`AgentReply::Files`].
    #[n(17)]
    FindFiles {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        query: String,
        /// At most [`MAX_FOUND_FILES`].
        #[n(2)]
        limit: u16,
    },
    /// Changes a prompt waiting in the thread's queue. Answered with
    /// [`AgentReply::Accepted`]; open channels learn of the queue as
    /// [`ThreadEvent::Queue`].
    #[n(16)]
    Queued {
        #[n(0)]
        session: SessionId,
        /// [`QueuedPrompt::id`].
        #[n(1)]
        id: u64,
        #[n(2)]
        action: QueueAction,
    },
    /// Renames a thread. The title is the user's from then on: titles the
    /// agent reports afterwards are dropped. Answered with
    /// [`AgentReply::Accepted`]; open channels learn of it as
    /// [`ThreadEvent::Title`].
    #[n(19)]
    SetTitle {
        #[n(0)]
        session: SessionId,
        /// One line of 1 to [`MAX_THREAD_TITLE`] bytes, without control
        /// characters, and not only blanks.
        #[n(1)]
        title: String,
    },
    /// Takes the conversation back to just before one of the user's prompts
    /// and, with `text`, sends an edited prompt from there. The records stay
    /// on disk; open channels learn of it as [`ThreadEvent::Rewound`], which
    /// hides everything from the prompt on. With `restore_files` the folder's
    /// files go back to how they were before that prompt, after the server
    /// saved how they are now. Refused while the agent works, with a prompt
    /// waiting, or for a prompt whose [`CheckpointEvent`] says it can't.
    /// Answered with [`AgentReply::Accepted`].
    #[n(20)]
    Rewind {
        #[n(0)]
        session: SessionId,
        /// The record number of the prompt to rewind before
        /// ([`CheckpointEvent::prompt`]).
        #[n(1)]
        prompt: u64,
        /// Restores the files too; refused unless the prompt's
        /// [`CheckpointEvent::files`] is set.
        #[n(2)]
        #[cbor(default)]
        #[serde(default)]
        restore_files: bool,
        /// The prompt to send once rewound, such as the edited one.
        #[n(3)]
        #[cbor(default)]
        #[serde(default)]
        text: Option<String>,
    },
    /// Starts a new thread that continues from the end of the turn that
    /// holds record `at_record`, with the records up to there; the thread
    /// stays as it is. The new thread has the same project, folder and
    /// settings, so it shares the folder's files with the original. Answered
    /// with [`AgentReply::Started`] and the new thread's session.
    #[n(21)]
    Fork {
        #[n(0)]
        session: SessionId,
        /// Any record of the turn to continue from
        /// ([`CheckpointEvent::fork`] says which turns can be).
        #[n(1)]
        at_record: u64,
    },
    /// Puts the folder's files back to how they were in the copy `saved`
    /// (the reference a [`RewoundEvent`] names: how the files were before a
    /// restore), after saving how they are now. The conversation stays as it
    /// is. Refused while the agent works, and for a reference that isn't one
    /// of this thread's copies. Answered with [`AgentReply::Accepted`]; open
    /// channels learn of it as a [`ThreadEvent::Warning`] that says what was
    /// written back and where the files from just before are kept.
    #[n(22)]
    RestoreFiles {
        #[n(0)]
        session: SessionId,
        /// A Git reference under `refs/atur/threads/`.
        #[n(1)]
        saved: String,
    },
    /// What a thread's agent does through Atur's own tools, as that thread:
    /// the server holds it to the thread's access and limits.
    #[n(23)]
    AsThread {
        #[n(0)]
        thread: SessionId,
        #[n(1)]
        call: crate::ThreadCall,
    },
    /// Another app's scheduled tasks on the server's computer (T3 Code's),
    /// read only. Answered with [`AgentReply::ScheduledTasks`], empty when
    /// there is no such app.
    #[n(24)]
    ListScheduledTasks,
    /// Lets prompts and reports from other threads in again after something
    /// held them ([`ThreadInfo::held`]), and resumes the queue. The user's
    /// next prompt does the same. Answered with [`AgentReply::Accepted`].
    #[n(25)]
    GoOn(#[n(0)] SessionId),
    /// The user's side of a thread's pull requests: how they stand, linking,
    /// watching and merging. The agent's goes through
    /// [`crate::ThreadCall::PullRequest`]. A server before it answers
    /// "unsupported".
    #[n(26)]
    PullRequests {
        #[n(0)]
        session: SessionId,
        #[n(1)]
        call: crate::PullRequestCall,
    },
}

/// The most paths a [`RewoundEvent`] names as not restored.
pub const MAX_NOT_RESTORED: usize = 50;

/// What a reference of [`AgentRequest::RestoreFiles`] starts with.
pub const SAVED_FILES_PREFIX: &str = "refs/atur/threads/";

/// The longest title a user gives a thread ([`AgentRequest::SetTitle`]).
pub const MAX_THREAD_TITLE: usize = 200;

/// What [`AgentRequest::Queued`] does to a queued prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum QueueAction {
    /// Replaces its text; its images stay.
    #[n(0)]
    Edit(#[n(0)] String),
    #[n(1)]
    Remove,
    /// Sends it now: as a steer while a turn runs, else as the next prompt.
    #[n(2)]
    Send,
}

/// The most files [`AgentRequest::FindFiles`] answers with.
pub const MAX_FOUND_FILES: usize = 200;
/// The longest query [`AgentRequest::FindFiles`] takes.
pub const MAX_FILE_QUERY: usize = 1024;
/// The most commands an agent or a thread lists.
pub const MAX_AGENT_COMMANDS: usize = 512;
/// The longest description of a command.
pub const MAX_COMMAND_TEXT: usize = 1024;

/// A command or skill an agent offers, typed as `/name` at the start of a
/// prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct AgentCommand {
    /// Without the slash.
    #[n(0)]
    pub name: String,
    #[n(1)]
    pub description: String,
    /// What it takes after its name, such as `[file]`.
    #[n(2)]
    pub hint: String,
}

/// The commands a thread's agent offers ([`ThreadEvent::Commands`]).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct CommandsEvent {
    #[n(0)]
    pub commands: Vec<AgentCommand>,
}

/// At most [`MAX_AGENT_COMMANDS`] commands with names of at most
/// [`MAX_AGENT_NAME`] and the rest of at most [`MAX_COMMAND_TEXT`] bytes.
pub fn validate_commands(commands: &[AgentCommand]) -> Result<(), ErrorCode> {
    if commands.len() > MAX_AGENT_COMMANDS
        || commands.iter().any(|command| {
            command.name.is_empty()
                || command.name.len() > MAX_AGENT_NAME
                || command.description.len() > MAX_COMMAND_TEXT
                || command.hint.len() > MAX_COMMAND_TEXT
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

/// The most background tasks a [`BackgroundEvent`] names.
pub const MAX_BACKGROUND_TASKS: usize = 32;

/// Something a thread's agent runs in the background: a command, a subagent
/// or a watch that goes on after the turn that started it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct BackgroundTask {
    /// The agent's own ID for it.
    #[n(0)]
    pub id: String,
    #[n(1)]
    pub kind: ToolKind,
    /// What it does, in a few words.
    #[n(2)]
    pub title: String,
}

/// What a thread's agent runs in the background now
/// ([`ThreadEvent::Background`]). The agent works on by itself when one ends,
/// so a thread with any is not finished, whatever its state says.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct BackgroundEvent {
    /// How many run, also those `tasks` has no room for.
    #[n(0)]
    pub count: u32,
    /// The oldest first, at most [`MAX_BACKGROUND_TASKS`].
    #[n(1)]
    pub tasks: Vec<BackgroundTask>,
}

/// At most [`MAX_BACKGROUND_TASKS`] tasks and no more than `count`, with IDs
/// of at most [`MAX_AGENT_NAME`] and titles of at most [`MAX_COMMAND_TEXT`]
/// bytes.
pub fn validate_background(background: &BackgroundEvent) -> Result<(), ErrorCode> {
    if background.tasks.len() > MAX_BACKGROUND_TASKS
        || u32::try_from(background.tasks.len()).is_ok_and(|named| named > background.count)
        || background
            .tasks
            .iter()
            .any(|task| short(&task.id).is_err() || task.title.len() > MAX_COMMAND_TEXT)
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

/// The most prompts a thread's queue holds.
pub const MAX_QUEUED_PROMPTS: usize = 64;

/// A prompt waiting for the running turn to end.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QueuedPrompt {
    /// Names it in [`AgentRequest::Queued`]; not reused while the server
    /// runs.
    #[n(0)]
    pub id: u64,
    #[n(1)]
    pub text: String,
    /// Read as [`ThreadEvent::Image`]'s are.
    #[n(2)]
    pub images: Vec<ImageEvent>,
}

/// The thread's queue after a change.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QueueEvent {
    /// In the order they run.
    #[n(0)]
    pub prompts: Vec<QueuedPrompt>,
    /// The user stopped the turn: nothing runs until they send again.
    #[n(1)]
    pub paused: bool,
}

/// How a thread's agent runs: its model, reasoning effort, fast mode and
/// access.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadSettings {
    /// The agent's default when `None`.
    #[n(0)]
    pub model: Option<String>,
    /// One of the model's [`AgentModel::efforts`]; its default when `None`.
    #[n(1)]
    pub effort: Option<String>,
    /// Faster output where the model offers it ([`AgentModel::fast`]).
    #[n(2)]
    pub fast: bool,
    #[n(3)]
    pub access: AgentAccess,
    /// Plan mode: the agent explores without changing anything and proposes
    /// a plan ([`ThreadEvent::PlanProposed`]) instead of carrying it out.
    /// Off from a peer before it.
    #[n(4)]
    #[cbor(default)]
    #[serde(default)]
    pub plan: bool,
}

impl ThreadSettings {
    fn validate(&self) -> Result<(), ErrorCode> {
        if matches!(self.access, AgentAccess::Unrecognized(_)) {
            return Err(ErrorCode::Unsupported);
        }
        for value in [&self.model, &self.effort].into_iter().flatten() {
            argument(value)?;
        }
        Ok(())
    }
}

/// A model an agent offers.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct AgentModel {
    /// What the agent is started with, such as `claude-opus-5-5`.
    #[n(0)]
    pub id: String,
    /// Its name, such as "Claude Opus 5.5".
    #[n(1)]
    pub label: String,
    /// The reasoning efforts it takes, lowest first, such as `low`.
    #[n(2)]
    pub efforts: Vec<String>,
    /// The effort it uses when none is chosen.
    #[n(3)]
    pub default_effort: Option<String>,
    /// Whether it has a fast mode.
    #[n(4)]
    pub fast: bool,
}

/// One thread of [`AgentRequest::ListThreads`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadListing {
    #[n(0)]
    pub session: SessionId,
    #[n(1)]
    pub project: crate::ProjectId,
    #[n(2)]
    pub provider: AgentProvider,
    #[n(3)]
    pub title: String,
    /// When its latest record happened, in Unix milliseconds; 0 when unknown.
    #[n(4)]
    pub updated: u64,
    /// `Working` during a turn, `Blocked` while it waits for an answer,
    /// `Done` after a turn nobody has looked at, `Idle` otherwise.
    #[n(5)]
    pub state: AgentState,
    /// How many tasks its agent runs in the background; 0 from a server
    /// before it.
    #[n(6)]
    #[cbor(default)]
    #[serde(default)]
    pub background: u32,
    /// The thread that delegated to it; `None` for a thread of the user's
    /// and from a server before it.
    #[n(7)]
    #[cbor(default)]
    #[serde(default)]
    pub parent: Option<SessionId>,
    /// Its latest linked pull request, as last read; `None` without one and
    /// from a server before it.
    #[n(8)]
    #[cbor(default)]
    #[serde(default)]
    pub pull_request: Option<crate::PullRequestBadge>,
}

/// What [`AgentRequest::ImportAll`] did.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ImportSummary {
    /// Projects added.
    #[n(0)]
    pub projects: u32,
    /// Projects that had no logo and got the other app's icon.
    #[n(1)]
    pub icons: u32,
    /// Conversations continued as threads.
    #[n(2)]
    pub threads: u32,
    /// Conversations left alone because the other app still runs them.
    #[n(3)]
    pub running: u32,
    /// Conversations that could not be continued, such as one whose agent
    /// session isn't on this computer.
    #[n(4)]
    pub failed: u32,
}

/// A conversation of another app that a thread can continue.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ImportableThread {
    /// The other app's ID for it.
    #[n(0)]
    pub source: String,
    #[n(1)]
    pub title: String,
    /// The other app's name for its project.
    #[n(2)]
    pub project: String,
    /// Where it ran: its worktree, or its project's folder.
    #[n(3)]
    pub directory: ServerPath,
    #[n(4)]
    pub agent: AgentProvider,
    /// When it last changed, in milliseconds since 1970.
    #[n(5)]
    pub updated: u64,
    /// The thread that already continues it.
    #[n(6)]
    pub thread: Option<SessionId>,
    /// The other app still runs its agent session: continuing it here too
    /// makes two agents write to one conversation.
    #[n(7)]
    pub running: bool,
    #[n(8)]
    pub archived: bool,
    /// Its project's folder, when it ran in a worktree elsewhere.
    #[n(9)]
    pub root: ServerPath,
}

/// Which conversation to continue ([`AgentRequest::Import`]), and the
/// project its thread belongs to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ImportThread {
    #[n(0)]
    pub project: crate::ProjectId,
    #[n(1)]
    pub operation: crate::OperationId,
    /// [`ImportableThread::source`].
    #[n(2)]
    pub source: String,
}

/// A piece of an image ([`AgentRequest::Blob`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct BlobChunk {
    #[n(0)]
    pub offset: u64,
    /// The image's whole size; the client asks again from `offset + bytes`
    /// until it has all of it.
    #[n(1)]
    pub total: u64,
    #[n(2)]
    #[cbor(with = "crate::wire::cbor::bytes")]
    pub bytes: Vec<u8>,
}

/// Whether `text` names an image: a lowercase hex SHA-256.
pub fn is_blob_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn blob_hash(text: &str) -> Result<(), ErrorCode> {
    if is_blob_hash(text) {
        Ok(())
    } else {
        Err(ErrorCode::BadRequest)
    }
}

/// What a thread works on outside it, such as an issue: apps show the label
/// and title and open the URL.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadLink {
    /// A short name, such as the issue's key (`ATUR-11`).
    #[n(0)]
    pub label: String,
    #[n(1)]
    pub title: String,
    /// Always `https://`.
    #[n(2)]
    pub url: String,
}

impl ThreadLink {
    /// Checks the limits: a label of 1 to [`MAX_LINK_LABEL`] bytes, a title
    /// up to [`MAX_LINK_TITLE`], and an `https://` URL up to
    /// [`MAX_LINK_URL`].
    pub fn validate(&self) -> Result<(), ErrorCode> {
        if self.label.is_empty()
            || self.label.len() > MAX_LINK_LABEL
            || self.title.len() > MAX_LINK_TITLE
            || self.url.len() > MAX_LINK_URL
            || !self.url.starts_with("https://")
        {
            return Err(ErrorCode::BadRequest);
        }
        Ok(())
    }
}

/// Whether `c` is a bidirectional-control or zero-width character: invisible
/// ones that can make a title read as something else.
#[must_use]
pub fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// A thread title a user typed: one line, not blank, at most
/// [`MAX_THREAD_TITLE`] bytes, no control, bidirectional or zero-width
/// characters.
pub(crate) fn thread_title(title: &str) -> Result<(), ErrorCode> {
    if title.trim().is_empty()
        || title.len() > MAX_THREAD_TITLE
        || title
            .chars()
            .any(|c| c.is_control() || is_invisible_format(c))
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

fn link(link: Option<&ThreadLink>) -> Result<(), ErrorCode> {
    link.map_or(Ok(()), ThreadLink::validate)
}

/// The triggers a [`ThreadOrigin`] names.
pub const ORIGIN_TRIGGERS: [&str; 4] = ["schedule", "webhook", "issue", "manual"];

/// Who started a thread when it was not a person typing: an automation of
/// Atur Cloud. Apps show it as a mark on the thread and open the URL.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadOrigin {
    /// The automation's name.
    #[n(0)]
    pub label: String,
    /// One of [`ORIGIN_TRIGGERS`].
    #[n(1)]
    pub trigger: String,
    /// Where to read more, such as the automation's page. Always `https://`.
    #[n(2)]
    pub url: Option<String>,
}

impl ThreadOrigin {
    /// Checks the limits: a label of 1 to [`MAX_ORIGIN_LABEL`] bytes, one of
    /// [`ORIGIN_TRIGGERS`], and no URL or an `https://` one up to
    /// [`MAX_LINK_URL`].
    pub fn validate(&self) -> Result<(), ErrorCode> {
        if self.label.is_empty()
            || self.label.len() > MAX_ORIGIN_LABEL
            || !ORIGIN_TRIGGERS.contains(&self.trigger.as_str())
            || self
                .url
                .as_ref()
                .is_some_and(|url| url.len() > MAX_LINK_URL || !url.starts_with("https://"))
        {
            return Err(ErrorCode::BadRequest);
        }
        Ok(())
    }
}

fn origin(origin: Option<&ThreadOrigin>) -> Result<(), ErrorCode> {
    origin.map_or(Ok(()), ThreadOrigin::validate)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct StartThread {
    #[n(0)]
    pub project: crate::ProjectId,
    #[n(1)]
    pub operation: crate::OperationId,
    #[n(2)]
    pub directory: ServerPath,
    #[n(3)]
    pub agent: AgentProvider,
    /// The agent's default when `None`.
    #[n(4)]
    pub model: Option<String>,
    #[n(5)]
    pub access: AgentAccess,
    /// An agent session to continue, such as one started in a terminal.
    #[n(6)]
    pub resume: Option<String>,
    /// The first prompt, sent once the agent is ready.
    #[n(7)]
    pub prompt: Option<String>,
    /// What the thread works on, such as an issue.
    #[n(8)]
    #[cbor(default)]
    #[serde(default)]
    pub link: Option<ThreadLink>,
    /// The model's default when `None`.
    #[n(9)]
    #[cbor(default)]
    #[serde(default)]
    pub effort: Option<String>,
    #[n(10)]
    #[cbor(default)]
    #[serde(default)]
    pub fast: bool,
    /// The first prompt's images.
    #[n(11)]
    #[cbor(default)]
    #[serde(default)]
    pub images: Vec<PromptImage>,
    /// The automation that starts the thread, if one does. Boxed so a start
    /// stays small beside the other requests.
    #[n(12)]
    #[cbor(default)]
    #[serde(default)]
    pub origin: Option<Box<ThreadOrigin>>,
    /// Starts in plan mode ([`ThreadSettings::plan`]).
    #[n(13)]
    #[cbor(default)]
    #[serde(default)]
    pub plan: bool,
}

/// An image the user sends with a prompt, such as a pasted screenshot.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PromptImage {
    /// One of [`PROMPT_IMAGE_TYPES`]; the server checks it against the
    /// bytes.
    #[n(0)]
    pub media_type: String,
    #[n(1)]
    #[cbor(with = "crate::wire::cbor::bytes")]
    pub data: Vec<u8>,
}

impl std::fmt::Debug for PromptImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptImage")
            .field("media_type", &self.media_type)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// The type of an image from its first bytes: one of
/// [`PROMPT_IMAGE_TYPES`], or `None` for anything else.
pub fn sniff_image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// At most [`MAX_PROMPT_IMAGES`] images of [`PROMPT_IMAGE_TYPES`], together
/// at most [`MAX_PROMPT_IMAGE_BYTES`], none empty.
pub fn validate_prompt_images(images: &[PromptImage]) -> Result<(), ErrorCode> {
    let total: usize = images.iter().map(|image| image.data.len()).sum();
    if images.len() > MAX_PROMPT_IMAGES
        || total > MAX_PROMPT_IMAGE_BYTES
        || images.iter().any(|image| {
            image.data.is_empty() || !PROMPT_IMAGE_TYPES.contains(&image.media_type.as_str())
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum AgentReply {
    #[n(0)]
    Agents(#[n(0)] Vec<AgentOption>),
    #[n(1)]
    Started(#[n(0)] SessionInfo),
    #[n(2)]
    Opened(#[n(0)] Box<ThreadOpened>),
    #[n(3)]
    History(#[n(0)] ThreadPage),
    /// A prompt, interrupt or answer was handed to the agent.
    #[n(4)]
    Accepted,
    #[n(5)]
    Blob(#[n(0)] BlobChunk),
    #[n(6)]
    Imports(#[n(0)] Vec<ImportableThread>),
    #[n(7)]
    ImportedAll(#[n(0)] ImportSummary),
    #[n(8)]
    Threads(#[n(0)] Vec<ThreadListing>),
    /// Paths relative to the thread's folder ([`AgentRequest::FindFiles`]).
    #[n(9)]
    Files(#[n(0)] Vec<String>),
    /// How threads stand ([`crate::ThreadCall::Status`]).
    #[n(10)]
    Statuses(#[n(0)] Vec<crate::ThreadStatus>),
    #[n(11)]
    ScheduledTasks(#[n(0)] Vec<crate::ScheduledTask>),
    /// A thread's pull requests ([`crate::PullRequestCall`]).
    #[n(12)]
    PullRequests(#[n(0)] Box<crate::ThreadPullRequests>),
    /// What was done, or what was read, as text for an agent, at most
    /// [`crate::MAX_PULL_REQUEST_REPLY`] bytes.
    #[n(13)]
    Text(#[n(0)] String),
}

/// An agent a client may offer for a new thread.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct AgentOption {
    #[n(0)]
    pub provider: AgentProvider,
    /// Whether the server can start it now.
    #[n(1)]
    pub available: bool,
    /// Why it can't, such as "codex is not installed".
    #[n(2)]
    pub reason: Option<String>,
    /// The models to choose from, the default first; empty when the agent
    /// picks its own.
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub models: Vec<AgentModel>,
    /// Its commands and skills outside any project; a thread's agent
    /// reports its own as [`ThreadEvent::Commands`].
    #[n(4)]
    #[cbor(default)]
    #[serde(default)]
    pub commands: Vec<AgentCommand>,
    /// Whether its threads can run in plan mode ([`ThreadSettings::plan`]).
    /// Off from a peer before it, so no toggle is offered to such a server.
    #[n(5)]
    #[cbor(default)]
    #[serde(default)]
    pub plan: bool,
    /// What its threads can do with earlier messages; nothing from a peer
    /// before it.
    #[n(6)]
    #[cbor(default)]
    #[serde(default)]
    pub history: AgentHistory,
}

/// Which of the actions on earlier messages an agent's threads have.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct AgentHistory {
    /// Rewinding to before a prompt ([`AgentRequest::Rewind`]).
    #[n(0)]
    #[cbor(default)]
    #[serde(default)]
    pub rewind: bool,
    /// Forking from the end of a turn ([`AgentRequest::Fork`]).
    #[n(1)]
    #[cbor(default)]
    #[serde(default)]
    pub fork: bool,
}

/// The reply to [`AgentRequest::Open`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadOpened {
    #[n(0)]
    pub channel: ChannelId,
    #[n(1)]
    pub info: ThreadInfo,
    /// The latest records, oldest first. Records after them arrive on the
    /// channel, with no gap and no overlap.
    #[n(2)]
    pub records: Vec<ThreadRecord>,
    /// Older records exist; page them with [`AgentRequest::History`].
    #[n(3)]
    pub more_before: bool,
    /// Set when the client's `after` fell inside a part of the thread the
    /// server has merged since (see [`ThreadRecord`]): the client drops the
    /// records it has from this number on, and `records` start there.
    #[n(4)]
    #[cbor(default)]
    #[serde(default)]
    pub restart: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadPage {
    #[n(0)]
    pub records: Vec<ThreadRecord>,
    #[n(1)]
    pub more_before: bool,
}

/// A thread's state when it was opened. Later changes arrive as events.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadInfo {
    #[n(0)]
    pub provider: AgentProvider,
    #[n(1)]
    pub title: String,
    #[n(2)]
    pub state: AgentState,
    /// The agent's own session ID, which continues the conversation, also in
    /// a terminal (`claude --resume`, `codex resume`).
    #[n(3)]
    pub agent_session: Option<String>,
    #[n(4)]
    pub model: Option<String>,
    /// Approvals waiting for an answer.
    #[n(5)]
    pub pending: Vec<Approval>,
    /// The terminal session the conversation was handed to
    /// ([`AgentRequest::OpenInTerminal`]); the thread takes no prompts while
    /// it is set. Later changes arrive as [`ThreadEvent::HandedOff`].
    #[n(6)]
    #[cbor(default)]
    #[serde(default)]
    pub terminal: Option<SessionId>,
    /// What the thread works on ([`AgentRequest::SetLink`]). Later changes
    /// arrive as [`ThreadEvent::Linked`].
    #[n(7)]
    #[cbor(default)]
    #[serde(default)]
    pub link: Option<ThreadLink>,
    /// How its agent runs ([`AgentRequest::Configure`]); `None` from a
    /// server before it. Later changes arrive as [`ThreadEvent::Configured`].
    #[n(8)]
    #[cbor(default)]
    #[serde(default)]
    pub settings: Option<ThreadSettings>,
    /// Prompts waiting for the running turn. Later changes arrive as
    /// [`ThreadEvent::Queue`].
    #[n(9)]
    #[cbor(default)]
    #[serde(default)]
    pub queue: QueueEvent,
    /// The commands its running agent offers; empty until the agent
    /// started. Later changes arrive as [`ThreadEvent::Commands`].
    #[n(10)]
    #[cbor(default)]
    #[serde(default)]
    pub commands: Vec<AgentCommand>,
    /// The automation that started the thread; `None` for a thread a person
    /// started and from a server before it.
    #[n(11)]
    #[cbor(default)]
    #[serde(default)]
    pub origin: Option<ThreadOrigin>,
    /// Questions waiting for an answer. Later changes arrive as
    /// [`ThreadEvent::QuestionRequested`] and
    /// [`ThreadEvent::QuestionResolved`].
    #[n(12)]
    #[cbor(default)]
    #[serde(default)]
    pub pending_questions: Vec<QuestionRequest>,
    /// What its agent runs in the background. Later changes arrive as
    /// [`ThreadEvent::Background`].
    #[n(13)]
    #[cbor(default)]
    #[serde(default)]
    pub background: BackgroundEvent,
    /// The thread that delegated to it and those it delegated to; `None`
    /// without any and from a server before it.
    #[n(14)]
    #[cbor(default)]
    #[serde(default)]
    pub family: Option<crate::ThreadFamily>,
    /// What other threads sent waits for the user. Later changes arrive as
    /// [`ThreadEvent::Held`].
    #[n(15)]
    #[cbor(default)]
    #[serde(default)]
    pub held: Option<crate::Held>,
}

/// What a project's session list says about a thread.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadSummary {
    #[n(0)]
    pub provider: AgentProvider,
    #[n(1)]
    pub title: String,
}

/// One event of a thread. Records are numbered from 1 in the order they
/// happened. Once a turn ends the server merges each item's deltas into one
/// record and keeps only the turn's last diff, so stored history skips the
/// numbers it merged.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadRecord {
    #[n(0)]
    pub seq: u64,
    /// Unix milliseconds.
    #[n(1)]
    pub time: u64,
    #[n(2)]
    pub event: ThreadEvent,
}

open_enum! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
    pub enum AgentAccess {
        /// Ask before commands and edits the agent does not consider safe.
        #[default]
        Ask = 0,
        /// Edit files without asking; ask before commands.
        AcceptEdits = 1,
        /// Never ask.
        Full = 2,
    }
}

open_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum AgentDecision {
        Allow = 0,
        /// Allow, and stop asking about the same thing in this thread.
        AllowForSession = 1,
        /// Deny, and let the agent carry on.
        Deny = 2,
        /// Deny and stop the turn.
        DenyAndStop = 3,
    }
}

open_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum ToolKind {
        Command = 0,
        Edit = 1,
        Read = 2,
        Search = 3,
        Fetch = 4,
        Mcp = 5,
        Other = 6,
        /// A tool call that runs a subagent, such as Claude Code's `Task`; the
        /// subagent's own tool calls name it in [`ToolStarted::parent`].
        Subagent = 7,
    }
}

open_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum FileChangeKind {
        Add = 0,
        Update = 1,
        Delete = 2,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Approval {
    #[n(0)]
    pub id: String,
    #[n(1)]
    pub kind: ToolKind,
    /// What the agent wants to do, such as the command line.
    #[n(2)]
    pub title: String,
    /// The tool call it belongs to.
    #[n(3)]
    pub item: Option<String>,
    #[n(4)]
    pub can_allow_for_session: bool,
}

/// A question the agent asks the user, in one or more parts. The thread
/// waits for [`AgentRequest::AnswerQuestion`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QuestionRequest {
    /// Names it in [`AgentRequest::AnswerQuestion`].
    #[n(0)]
    pub id: String,
    /// The tool call it belongs to.
    #[n(1)]
    pub item: Option<String>,
    /// At most [`MAX_QUESTIONS`], at least one.
    #[n(2)]
    pub questions: Vec<Question>,
}

/// One part of a [`QuestionRequest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Question {
    /// A short label, such as "Database".
    #[n(0)]
    pub header: String,
    /// The question itself.
    #[n(1)]
    pub text: String,
    /// The answers the agent suggests; empty for a question that takes text
    /// only. At most [`MAX_QUESTION_OPTIONS`].
    #[n(2)]
    pub options: Vec<QuestionOption>,
    /// More than one option may be chosen.
    #[n(3)]
    pub multi_select: bool,
    /// The user may type an answer of their own, next to the options.
    #[n(4)]
    pub allow_text: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QuestionOption {
    #[n(0)]
    pub label: String,
    #[n(1)]
    pub description: String,
}

/// The user's answer to one [`Question`]: the labels of the options they
/// chose, and the text they typed.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QuestionAnswer {
    #[n(0)]
    pub selected: Vec<String>,
    #[n(1)]
    pub text: Option<String>,
}

/// A question no longer waits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct QuestionResolvedEvent {
    #[n(0)]
    pub id: String,
    /// `true` when a client answered it, `false` when it was declined, the
    /// agent withdrew it or its turn ended.
    #[n(1)]
    pub answered: bool,
}

impl QuestionRequest {
    /// Checks the limits: an ID, up to [`MAX_QUESTIONS`] questions (one at
    /// least) with up to [`MAX_QUESTION_OPTIONS`] options each, and no text
    /// over [`MAX_QUESTION_TEXT`].
    pub fn validate(&self) -> Result<(), ErrorCode> {
        short(&self.id)?;
        if self.questions.is_empty()
            || self.questions.len() > MAX_QUESTIONS
            || self.questions.iter().any(|question| {
                question.options.len() > MAX_QUESTION_OPTIONS
                    || question.header.len() > MAX_QUESTION_TEXT
                    || question.text.len() > MAX_QUESTION_TEXT
                    || question.options.iter().any(|option| {
                        option.label.is_empty()
                            || option.label.len() > MAX_QUESTION_TEXT
                            || option.description.len() > MAX_QUESTION_TEXT
                    })
            })
        {
            return Err(ErrorCode::BadRequest);
        }
        Ok(())
    }
}

/// At most [`MAX_QUESTIONS`] answers, each with a chosen label or a
/// non-blank text, at most [`MAX_QUESTION_OPTIONS`] chosen labels, no text
/// over [`MAX_QUESTION_TEXT`].
pub fn validate_answers(answers: &[QuestionAnswer]) -> Result<(), ErrorCode> {
    if answers.len() > MAX_QUESTIONS
        || answers.iter().any(|answer| {
            (answer.selected.is_empty()
                && answer
                    .text
                    .as_deref()
                    .is_none_or(|text| text.trim().is_empty()))
                || answer.selected.len() > MAX_QUESTION_OPTIONS
                || answer
                    .selected
                    .iter()
                    .any(|label| label.len() > MAX_QUESTION_TEXT)
                || answer
                    .text
                    .as_ref()
                    .is_some_and(|text| text.len() > MAX_QUESTION_TEXT)
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct FileChange {
    #[n(0)]
    pub path: String,
    #[n(1)]
    pub kind: FileChangeKind,
    /// A unified diff when the agent reports one.
    #[n(2)]
    pub diff: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct Usage {
    #[n(0)]
    pub input_tokens: u64,
    #[n(1)]
    pub cached_input_tokens: u64,
    #[n(2)]
    pub output_tokens: u64,
    /// The tokens the conversation takes up in the model's context now; 0
    /// when the agent does not say (and from a peer before the field).
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub context_tokens: u64,
    /// The size of the model's context in tokens; 0 when unknown (and from
    /// a peer before the field).
    #[n(4)]
    #[cbor(default)]
    #[serde(default)]
    pub context_window: u64,
}

/// The agent compacted the conversation's context
/// ([`ThreadEvent::Compacted`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct CompactedEvent {
    /// The agent did it on its own because the context was full, not on the
    /// user's request.
    #[n(0)]
    pub automatic: bool,
    /// The tokens the context held before; 0 when the agent does not say.
    #[n(1)]
    pub tokens_before: u64,
}

/// A usage limit of the agent's account is close or reached
/// ([`ThreadEvent::UsageLimit`]). Only those states are reported.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct UsageLimitEvent {
    /// The agent cannot go on until the limit resets.
    #[n(0)]
    pub reached: bool,
    /// How much of the limit is used, 0 to 100; 0 when the agent does not
    /// say.
    #[n(1)]
    pub used_percent: u8,
    /// When the limit resets, in Unix seconds; 0 when the agent does not say.
    #[n(2)]
    pub resets_at: u64,
}

/// Text that belongs to an item: a message, reasoning, or a tool's output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ItemText {
    #[n(0)]
    pub item: String,
    #[n(1)]
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ToolStarted {
    #[n(0)]
    pub item: String,
    #[n(1)]
    pub kind: ToolKind,
    #[n(2)]
    pub title: String,
    /// The subagent tool call this one runs inside; `None` for the agent's
    /// own. A client folds it into that call's row.
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ToolFinished {
    #[n(0)]
    pub item: String,
    #[n(1)]
    pub ok: bool,
    #[n(2)]
    pub output: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct FilesChanged {
    #[n(0)]
    pub item: String,
    #[n(1)]
    pub changes: Vec<FileChange>,
}

/// The user's prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PromptEvent {
    #[n(0)]
    pub text: String,
    /// The images sent with it, read as [`ThreadEvent::Image`]'s are.
    #[n(1)]
    #[cbor(default)]
    #[serde(default)]
    pub images: Vec<ImageEvent>,
    /// Sent into a running turn ([`AgentRequest::Prompt`]'s `steer`).
    #[n(2)]
    #[cbor(default)]
    #[serde(default)]
    pub steer: bool,
    /// Which thread it comes from; `None` when the user sent it.
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub from: Option<crate::PromptFrom>,
}

/// The agent's session exists; its ID continues the conversation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ReadyEvent {
    #[n(0)]
    pub agent_session: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct TurnStartedEvent {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct TurnFinishedEvent {
    #[n(0)]
    pub outcome: TurnOutcome,
}

/// The agent's diff of everything the turn changed so far.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct TurnDiffEvent {
    #[n(0)]
    pub diff: String,
}

/// An approval no longer waits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ApprovalResolvedEvent {
    #[n(0)]
    pub id: String,
    /// How it was answered, from any client; `None` when the agent withdrew
    /// it or its turn ended.
    #[n(1)]
    pub decision: Option<AgentDecision>,
}

/// A title, a warning: one line of text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct TextEvent {
    #[n(0)]
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ExitedEvent {
    #[n(0)]
    pub code: Option<i32>,
}

/// The conversation moved to a terminal, or came back from one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct HandedOffEvent {
    /// The terminal session that now drives the agent; `None` when the
    /// thread took the conversation back. What happened in the terminal is
    /// in the agent's own session, not in the thread's records.
    #[n(0)]
    pub terminal: Option<SessionId>,
}

/// An image the agent saw or showed, such as a screenshot a tool read. The
/// record holds no image data: clients read the image, a WebP, with
/// [`AgentRequest::Blob`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ImageEvent {
    /// The message or tool call it belongs to.
    #[n(0)]
    pub item: String,
    /// The SHA-256 of the image as the agent reported it, in lowercase hex;
    /// the same image has the same hash in every thread.
    #[n(1)]
    pub hash: String,
    /// Bytes of the WebP.
    #[n(2)]
    pub size: u64,
    #[n(3)]
    pub width: u32,
    #[n(4)]
    pub height: u32,
    /// Bytes of the thumbnail, a WebP of at most 480 pixels a side.
    #[n(5)]
    pub thumbnail_size: u64,
}

/// The thread's link changed ([`AgentRequest::SetLink`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct LinkedEvent {
    /// `None` when the link was removed.
    #[n(0)]
    pub link: Option<ThreadLink>,
}

/// What can be done with one of the user's prompts: sent by the server after
/// the [`ThreadEvent::Prompt`] it starts a turn with, and again when the turn
/// ends. The latest one for a prompt wins. A prompt without one (older
/// threads, steers, imported turns) has no actions.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct CheckpointEvent {
    /// The record number of the [`ThreadEvent::Prompt`] this is about.
    #[n(0)]
    pub prompt: u64,
    /// The folder's files were saved before the turn, so
    /// [`AgentRequest::Rewind`] may restore them. Not for a folder that is
    /// no Git checkout, or too big or slow to save.
    #[n(1)]
    #[cbor(default)]
    #[serde(default)]
    pub files: bool,
    /// The conversation can go back to before the prompt.
    #[n(2)]
    #[cbor(default)]
    #[serde(default)]
    pub rewind: bool,
    /// The turn ended and its end can start a fork ([`AgentRequest::Fork`]
    /// with any record of the turn).
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub fork: bool,
}

/// The conversation went back to before a prompt ([`AgentRequest::Rewind`]).
/// Records from `to` up to this one are no longer part of the conversation:
/// they stay on disk, and clients hide them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct RewoundEvent {
    /// The record number of the prompt the conversation went back to before.
    #[n(0)]
    pub to: u64,
    /// The files were restored too.
    #[n(1)]
    #[cbor(default)]
    #[serde(default)]
    pub files: bool,
    /// Where the files as they were before the restore are kept: a Git
    /// reference of the folder's repository, such as
    /// `refs/atur/threads/<id>/before-revert-3-1796000000000`.
    #[n(2)]
    #[cbor(default)]
    #[serde(default)]
    pub saved: Option<String>,
    /// Paths of files left as they are because restoring them could have
    /// removed files the saved copy doesn't hold (a folder where the copy
    /// had a file, a folder that became a repository of its own, a link in
    /// the way). At most [`MAX_NOT_RESTORED`]; the files were restored
    /// otherwise.
    #[n(3)]
    #[cbor(default)]
    #[serde(default)]
    pub not_restored: Vec<String>,
}

/// Something that happened in a thread. Mirrors the agent adapters' events,
/// plus the user's own prompts, so a thread's history reads as a
/// conversation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ThreadEvent {
    Prompt(PromptEvent),
    Ready(ReadyEvent),
    TurnStarted(TurnStartedEvent),
    TextDelta(ItemText),
    /// A whole reply item, when the agent reports one. It replaces the text
    /// that the item's deltas built up.
    Text(ItemText),
    ReasoningDelta(ItemText),
    ToolStarted(ToolStarted),
    ToolOutput(ItemText),
    ToolFinished(ToolFinished),
    FilesChanged(FilesChanged),
    TurnDiff(TurnDiffEvent),
    ApprovalRequested(Approval),
    ApprovalResolved(ApprovalResolvedEvent),
    Usage(Usage),
    Title(TextEvent),
    Warning(TextEvent),
    TurnFinished(TurnFinishedEvent),
    /// The agent's process ended.
    Exited(ExitedEvent),
    /// One side hands the conversation to the other: a terminal takes over,
    /// or the thread takes it back.
    HandedOff(HandedOffEvent),
    /// The thread was linked to something else, or its link removed.
    Linked(LinkedEvent),
    /// An image of a message or tool call.
    Image(ImageEvent),
    /// The thread's model, effort, fast mode or access changed.
    Configured(ThreadSettings),
    /// The thread's queue of prompts changed.
    Queue(QueueEvent),
    /// The commands the thread's agent offers changed.
    Commands(CommandsEvent),
    /// The agent asks the user a question and waits for the answer.
    QuestionRequested(QuestionRequest),
    /// A question no longer waits.
    QuestionResolved(QuestionResolvedEvent),
    /// The agent proposes a plan in plan mode ([`ThreadSettings::plan`]):
    /// `text` is the whole plan in Markdown. Nothing was carried out.
    PlanProposed(ItemText),
    /// The agent compacted the conversation's context.
    Compacted(CompactedEvent),
    /// The agent's usage limit is close or reached.
    UsageLimit(UsageLimitEvent),
    /// What can be done with a prompt: rewind, restore files, fork.
    Checkpoint(CheckpointEvent),
    /// The conversation went back to before a prompt.
    Rewound(RewoundEvent),
    /// What the agent runs in the background changed.
    Background(BackgroundEvent),
    /// The thread's agent started another thread that reports back to it.
    Delegated(crate::ThreadRef),
    /// What other threads sent waits for the user, or no longer does.
    Held(crate::HeldEvent),
    /// The pull requests linked to the thread, or whether they are watched,
    /// changed.
    PullRequests(crate::PullRequestsEvent),
    /// An event from a newer build, kept by its number.
    Unrecognized(u32),
}

impl<C> Encode<C> for ThreadEvent {
    fn encode<W: Write>(
        &self,
        encoder: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        match self {
            Self::Prompt(value) => open::encode_value(0, value, encoder, ctx),
            Self::Ready(value) => open::encode_value(1, value, encoder, ctx),
            Self::TurnStarted(value) => open::encode_value(2, value, encoder, ctx),
            Self::TextDelta(value) => open::encode_value(3, value, encoder, ctx),
            Self::Text(value) => open::encode_value(4, value, encoder, ctx),
            Self::ReasoningDelta(value) => open::encode_value(5, value, encoder, ctx),
            Self::ToolStarted(value) => open::encode_value(6, value, encoder, ctx),
            Self::ToolOutput(value) => open::encode_value(7, value, encoder, ctx),
            Self::ToolFinished(value) => open::encode_value(8, value, encoder, ctx),
            Self::FilesChanged(value) => open::encode_value(9, value, encoder, ctx),
            Self::TurnDiff(value) => open::encode_value(10, value, encoder, ctx),
            Self::ApprovalRequested(value) => open::encode_value(11, value, encoder, ctx),
            Self::ApprovalResolved(value) => open::encode_value(12, value, encoder, ctx),
            Self::Usage(value) => open::encode_value(13, value, encoder, ctx),
            Self::Title(value) => open::encode_value(14, value, encoder, ctx),
            Self::Warning(value) => open::encode_value(15, value, encoder, ctx),
            Self::TurnFinished(value) => open::encode_value(16, value, encoder, ctx),
            Self::Exited(value) => open::encode_value(17, value, encoder, ctx),
            Self::HandedOff(value) => open::encode_value(18, value, encoder, ctx),
            Self::Linked(value) => open::encode_value(19, value, encoder, ctx),
            Self::Image(value) => open::encode_value(20, value, encoder, ctx),
            Self::Configured(value) => open::encode_value(21, value, encoder, ctx),
            Self::Queue(value) => open::encode_value(22, value, encoder, ctx),
            Self::Commands(value) => open::encode_value(23, value, encoder, ctx),
            Self::QuestionRequested(value) => open::encode_value(24, value, encoder, ctx),
            Self::QuestionResolved(value) => open::encode_value(25, value, encoder, ctx),
            Self::PlanProposed(value) => open::encode_value(26, value, encoder, ctx),
            Self::Compacted(value) => open::encode_value(27, value, encoder, ctx),
            Self::UsageLimit(value) => open::encode_value(28, value, encoder, ctx),
            Self::Checkpoint(value) => open::encode_value(29, value, encoder, ctx),
            Self::Rewound(value) => open::encode_value(30, value, encoder, ctx),
            Self::Background(value) => open::encode_value(31, value, encoder, ctx),
            Self::Delegated(value) => open::encode_value(32, value, encoder, ctx),
            Self::Held(value) => open::encode_value(33, value, encoder, ctx),
            Self::PullRequests(value) => open::encode_value(34, value, encoder, ctx),
            Self::Unrecognized(index) => open::encode_unit(*index, encoder),
        }
    }
}

impl<'b, C> Decode<'b, C> for ThreadEvent {
    fn decode(decoder: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, DecodeError> {
        let index = match open::variant(decoder)? {
            Variant::Value(index) => index,
            // Every event has a value; a bare number is from a newer build.
            Variant::Unit(index) => return Ok(Self::Unrecognized(index)),
        };
        Ok(match index {
            0 => Self::Prompt(decoder.decode_with(ctx)?),
            1 => Self::Ready(decoder.decode_with(ctx)?),
            2 => Self::TurnStarted(decoder.decode_with(ctx)?),
            3 => Self::TextDelta(decoder.decode_with(ctx)?),
            4 => Self::Text(decoder.decode_with(ctx)?),
            5 => Self::ReasoningDelta(decoder.decode_with(ctx)?),
            6 => Self::ToolStarted(decoder.decode_with(ctx)?),
            7 => Self::ToolOutput(decoder.decode_with(ctx)?),
            8 => Self::ToolFinished(decoder.decode_with(ctx)?),
            9 => Self::FilesChanged(decoder.decode_with(ctx)?),
            10 => Self::TurnDiff(decoder.decode_with(ctx)?),
            11 => Self::ApprovalRequested(decoder.decode_with(ctx)?),
            12 => Self::ApprovalResolved(decoder.decode_with(ctx)?),
            13 => Self::Usage(decoder.decode_with(ctx)?),
            14 => Self::Title(decoder.decode_with(ctx)?),
            15 => Self::Warning(decoder.decode_with(ctx)?),
            16 => Self::TurnFinished(decoder.decode_with(ctx)?),
            17 => Self::Exited(decoder.decode_with(ctx)?),
            18 => Self::HandedOff(decoder.decode_with(ctx)?),
            19 => Self::Linked(decoder.decode_with(ctx)?),
            20 => Self::Image(decoder.decode_with(ctx)?),
            21 => Self::Configured(decoder.decode_with(ctx)?),
            22 => Self::Queue(decoder.decode_with(ctx)?),
            23 => Self::Commands(decoder.decode_with(ctx)?),
            24 => Self::QuestionRequested(decoder.decode_with(ctx)?),
            25 => Self::QuestionResolved(decoder.decode_with(ctx)?),
            26 => Self::PlanProposed(decoder.decode_with(ctx)?),
            27 => Self::Compacted(decoder.decode_with(ctx)?),
            28 => Self::UsageLimit(decoder.decode_with(ctx)?),
            29 => Self::Checkpoint(decoder.decode_with(ctx)?),
            30 => Self::Rewound(decoder.decode_with(ctx)?),
            31 => Self::Background(decoder.decode_with(ctx)?),
            32 => Self::Delegated(decoder.decode_with(ctx)?),
            33 => Self::Held(decoder.decode_with(ctx)?),
            34 => Self::PullRequests(decoder.decode_with(ctx)?),
            other => Self::Unrecognized(open::unrecognized(decoder, Variant::Value(other))?),
        })
    }
}

/// Why a turn failed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct FailedOutcome {
    #[n(0)]
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed(FailedOutcome),
    /// An outcome from a newer build, kept by its number.
    Unrecognized(u32),
}

impl<C> Encode<C> for TurnOutcome {
    fn encode<W: Write>(
        &self,
        encoder: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), EncodeError<W::Error>> {
        match self {
            Self::Completed => open::encode_unit(0, encoder),
            Self::Interrupted => open::encode_unit(1, encoder),
            Self::Failed(reason) => open::encode_value(2, reason, encoder, ctx),
            Self::Unrecognized(index) => open::encode_unit(*index, encoder),
        }
    }
}

impl<'b, C> Decode<'b, C> for TurnOutcome {
    fn decode(decoder: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, DecodeError> {
        Ok(match open::variant(decoder)? {
            Variant::Unit(0) => Self::Completed,
            Variant::Unit(1) => Self::Interrupted,
            Variant::Value(2) => Self::Failed(decoder.decode_with(ctx)?),
            other => Self::Unrecognized(open::unrecognized(decoder, other)?),
        })
    }
}

/// Cuts `text` to [`MAX_EVENT_TEXT`] bytes at a character boundary and says
/// so at the end. Returns whether it cut.
pub fn truncate_event_text(text: &mut String) -> bool {
    const MARK: &str = "\n… (cut)";
    if text.len() <= MAX_EVENT_TEXT {
        return false;
    }
    let mut end = MAX_EVENT_TEXT - MARK.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(MARK);
    true
}

fn short(text: &str) -> Result<(), ErrorCode> {
    if text.is_empty() || text.len() > MAX_AGENT_NAME {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

/// Whether `text` may be a model name or agent session ID: what a server
/// checks before it stores one an agent reported.
pub fn is_agent_argument(text: &str) -> bool {
    argument(text).is_ok()
}

/// A model name or agent session ID becomes a command-line argument of the
/// agent: it must not read as an option (`--dangerously-...`) or hold
/// anything a name doesn't need.
pub(crate) fn argument(text: &str) -> Result<(), ErrorCode> {
    short(text)?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._:/@+[]-".contains(c);
    if text.starts_with('-') || !text.chars().all(allowed) {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

/// A recorded prompt's images: at most [`MAX_PROMPT_IMAGES`], by hash.
fn prompt_images(images: &[ImageEvent]) -> Result<(), ErrorCode> {
    if images.len() > MAX_PROMPT_IMAGES {
        return Err(ErrorCode::BadRequest);
    }
    images.iter().try_for_each(|image| blob_hash(&image.hash))
}

/// At most [`MAX_QUEUED_PROMPTS`] prompts, each as a recorded prompt.
pub fn validate_queue(queue: &QueueEvent) -> Result<(), ErrorCode> {
    if queue.prompts.len() > MAX_QUEUED_PROMPTS {
        return Err(ErrorCode::BadRequest);
    }
    queue
        .prompts
        .iter()
        .try_for_each(|prompt| prompt_images(&prompt.images))
}

/// A prompt's text: not over [`MAX_PROMPT`], and not blank unless images
/// come with it.
pub(crate) fn prompt(text: &str, images: &[PromptImage]) -> Result<(), ErrorCode> {
    if (text.trim().is_empty() && images.is_empty()) || text.len() > MAX_PROMPT {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

impl AgentRequest {
    /// Checks what a client sent before the server acts on it. Values from a
    /// newer client are refused, never guessed at.
    pub fn validate(&self) -> Result<(), ErrorCode> {
        match self {
            Self::Start(start) => {
                crate::validate_path(&start.directory)?;
                if matches!(start.agent, AgentProvider::Unrecognized(_))
                    || matches!(start.access, AgentAccess::Unrecognized(_))
                {
                    return Err(ErrorCode::Unsupported);
                }
                if let Some(model) = &start.model {
                    argument(model)?;
                }
                if let Some(effort) = &start.effort {
                    argument(effort)?;
                }
                if let Some(resume) = &start.resume {
                    argument(resume)?;
                }
                link(start.link.as_ref())?;
                origin(start.origin.as_deref())?;
                validate_prompt_images(&start.images)?;
                start
                    .prompt
                    .as_deref()
                    .map_or(Ok(()), |text| prompt(text, &start.images))
            }
            Self::SetLink { link: value, .. } => link(value.as_ref()),
            Self::SetTitle { title, .. } => thread_title(title),
            Self::Configure { settings, .. } => settings.validate(),
            Self::FindFiles { query, limit, .. }
                if query.len() > MAX_FILE_QUERY || usize::from(*limit) > MAX_FOUND_FILES =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::Queued { action, .. } => match action {
                QueueAction::Edit(text) if text.len() > MAX_PROMPT => Err(ErrorCode::BadRequest),
                _ => Ok(()),
            },
            Self::Rewind {
                prompt: seq, text, ..
            } => {
                if *seq == 0 {
                    return Err(ErrorCode::BadRequest);
                }
                text.as_deref().map_or(Ok(()), |text| prompt(text, &[]))
            }
            Self::Fork { at_record, .. } if *at_record == 0 => Err(ErrorCode::BadRequest),
            Self::RestoreFiles { saved, .. } => {
                if saved.len() > MAX_ORIGIN_LABEL
                    || !saved.starts_with(SAVED_FILES_PREFIX)
                    || saved.contains("..")
                    || saved.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err(ErrorCode::BadRequest);
                }
                Ok(())
            }
            Self::Import(import) => short(&import.source),
            Self::Blob { hash, .. } => blob_hash(hash),
            Self::Open { recent, .. } if usize::from(*recent) > MAX_THREAD_RECORDS => {
                Err(ErrorCode::BadRequest)
            }
            Self::History { max, .. } if *max == 0 || usize::from(*max) > MAX_THREAD_RECORDS => {
                Err(ErrorCode::BadRequest)
            }
            Self::Prompt { text, images, .. } => {
                validate_prompt_images(images)?;
                prompt(text, images)
            }
            Self::Answer {
                approval, decision, ..
            } => {
                short(approval)?;
                if matches!(decision, AgentDecision::Unrecognized(_)) {
                    return Err(ErrorCode::Unsupported);
                }
                Ok(())
            }
            Self::AnswerQuestion {
                question, answers, ..
            } => {
                short(question)?;
                answers.as_deref().map_or(Ok(()), validate_answers)
            }
            Self::AsThread { call, .. } => call.validate(),
            Self::PullRequests { call, .. } => call.validate(),
            Self::ListAgents
            | Self::FindFiles { .. }
            | Self::ListImports
            | Self::ImportAll
            | Self::ListScheduledTasks
            | Self::ListThreads
            | Self::Interrupt(_)
            | Self::GoOn(_)
            | Self::Open { .. }
            | Self::History { .. }
            | Self::OpenInTerminal(_)
            | Self::FromTerminal(_)
            | Self::Fork { .. } => Ok(()),
        }
    }
}

fn event_texts(event: &ThreadEvent) -> Vec<&str> {
    match event {
        ThreadEvent::Prompt(prompt) => {
            let mut texts = vec![prompt.text.as_str()];
            texts.extend(prompt.images.iter().map(|image| image.item.as_str()));
            texts
        }
        ThreadEvent::Ready(ready) => vec![&ready.agent_session],
        ThreadEvent::TextDelta(text)
        | ThreadEvent::Text(text)
        | ThreadEvent::ReasoningDelta(text)
        | ThreadEvent::ToolOutput(text)
        | ThreadEvent::PlanProposed(text) => vec![&text.item, &text.text],
        ThreadEvent::ToolStarted(tool) => {
            let mut texts = vec![tool.item.as_str(), tool.title.as_str()];
            texts.extend(tool.parent.as_deref());
            texts
        }
        ThreadEvent::ToolFinished(tool) => {
            let mut texts = vec![tool.item.as_str()];
            texts.extend(tool.output.as_deref());
            texts
        }
        ThreadEvent::FilesChanged(files) => {
            let mut texts = vec![files.item.as_str()];
            for change in &files.changes {
                texts.push(&change.path);
                texts.extend(change.diff.as_deref());
            }
            texts
        }
        ThreadEvent::TurnDiff(diff) => vec![&diff.diff],
        ThreadEvent::ApprovalRequested(approval) => vec![&approval.id, &approval.title],
        ThreadEvent::ApprovalResolved(resolved) => vec![&resolved.id],
        ThreadEvent::QuestionRequested(request) => {
            let mut texts = vec![request.id.as_str()];
            texts.extend(request.item.as_deref());
            for question in &request.questions {
                texts.push(&question.header);
                texts.push(&question.text);
                for option in &question.options {
                    texts.push(&option.label);
                    texts.push(&option.description);
                }
            }
            texts
        }
        ThreadEvent::QuestionResolved(resolved) => vec![&resolved.id],
        ThreadEvent::Title(text) | ThreadEvent::Warning(text) => vec![&text.text],
        ThreadEvent::Delegated(child) => vec![&child.title],
        ThreadEvent::TurnFinished(TurnFinishedEvent {
            outcome: TurnOutcome::Failed(failed),
        }) => vec![&failed.reason],
        ThreadEvent::Linked(LinkedEvent { link: Some(link) }) => {
            vec![&link.label, &link.title, &link.url]
        }
        ThreadEvent::Image(image) => vec![&image.item],
        ThreadEvent::Rewound(RewoundEvent {
            saved,
            not_restored,
            ..
        }) => saved
            .iter()
            .chain(not_restored)
            .map(String::as_str)
            .collect(),
        // Commands and background tasks are checked as a whole by
        // `validate_commands` and `validate_background`.
        ThreadEvent::TurnStarted(_)
        | ThreadEvent::Background(_)
        | ThreadEvent::Commands(_)
        | ThreadEvent::Usage(_)
        | ThreadEvent::Compacted(_)
        | ThreadEvent::UsageLimit(_)
        | ThreadEvent::TurnFinished(_)
        | ThreadEvent::Exited(_)
        | ThreadEvent::HandedOff(_)
        | ThreadEvent::Held(_)
        | ThreadEvent::PullRequests(_)
        | ThreadEvent::Linked(_)
        | ThreadEvent::Checkpoint(_)
        | ThreadEvent::Unrecognized(_) => Vec::new(),
        ThreadEvent::Queue(queue) => queue
            .prompts
            .iter()
            .flat_map(|prompt| {
                std::iter::once(prompt.text.as_str())
                    .chain(prompt.images.iter().map(|image| image.item.as_str()))
            })
            .collect(),
        ThreadEvent::Configured(settings) => [&settings.model, &settings.effort]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect(),
    }
}

/// Records in order, at most [`MAX_THREAD_RECORDS`], no text over
/// [`MAX_EVENT_TEXT`], as every message and page carries them.
pub fn validate_records(records: &[ThreadRecord]) -> Result<(), ErrorCode> {
    for record in records {
        match &record.event {
            // Apps may pass it to `claude --resume` or `codex resume`.
            ThreadEvent::Ready(ready) => argument(&ready.agent_session)?,
            ThreadEvent::ApprovalRequested(Approval { id, .. })
            | ThreadEvent::ApprovalResolved(ApprovalResolvedEvent { id, .. })
            | ThreadEvent::QuestionResolved(QuestionResolvedEvent { id, .. }) => short(id)?,
            ThreadEvent::QuestionRequested(request) => request.validate()?,
            // Apps open it in a browser.
            ThreadEvent::Linked(linked) => link(linked.link.as_ref())?,
            // Apps start agents with them.
            ThreadEvent::Configured(settings) => settings.validate()?,
            // Clients ask for it by this hash.
            ThreadEvent::Image(image) => blob_hash(&image.hash)?,
            ThreadEvent::Prompt(prompt) => {
                prompt_images(&prompt.images)?;
                if let Some(from) = &prompt.from {
                    from.validate()?;
                }
            }
            ThreadEvent::Delegated(child) => child.validate()?,
            ThreadEvent::PullRequests(event) => crate::pull_requests::validate_event(event)?,
            ThreadEvent::Queue(queue) => validate_queue(queue)?,
            ThreadEvent::Commands(commands) => validate_commands(&commands.commands)?,
            ThreadEvent::Background(background) => validate_background(background)?,
            // Both name a record before themselves.
            ThreadEvent::Checkpoint(checkpoint)
                if checkpoint.prompt == 0 || checkpoint.prompt >= record.seq =>
            {
                return Err(ErrorCode::BadRequest);
            }
            ThreadEvent::Rewound(rewound)
                if rewound.to == 0
                    || rewound.to >= record.seq
                    || rewound.not_restored.len() > MAX_NOT_RESTORED =>
            {
                return Err(ErrorCode::BadRequest);
            }
            _ => {}
        }
    }
    if records.len() > MAX_THREAD_RECORDS
        || records.iter().any(|record| record.seq == 0)
        || records.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
        || records.iter().any(|record| {
            event_texts(&record.event)
                .iter()
                .any(|text| text.len() > MAX_EVENT_TEXT)
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}

/// What an `Opened` reply may carry.
fn validate_opened(opened: &ThreadOpened) -> Result<(), ErrorCode> {
    let info = &opened.info;
    if info.title.len() > MAX_AGENT_NAME
        || info.pending.len() > MAX_THREAD_RECORDS
        || info.pending.iter().any(|approval| {
            approval.id.is_empty()
                || approval.id.len() > MAX_AGENT_NAME
                || approval.title.len() > MAX_EVENT_TEXT
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    if let Some(session) = &info.agent_session {
        argument(session)?;
    }
    if let Some(model) = &info.model {
        argument(model)?;
    }
    if let Some(settings) = &info.settings {
        settings.validate()?;
    }
    if info.pending_questions.len() > MAX_THREAD_RECORDS {
        return Err(ErrorCode::BadRequest);
    }
    info.pending_questions
        .iter()
        .try_for_each(QuestionRequest::validate)?;
    validate_queue(&info.queue)?;
    validate_commands(&info.commands)?;
    validate_background(&info.background)?;
    if let Some(family) = &info.family {
        family.validate()?;
    }
    if info
        .queue
        .prompts
        .iter()
        .any(|prompt| prompt.text.len() > MAX_EVENT_TEXT)
    {
        return Err(ErrorCode::BadRequest);
    }
    link(info.link.as_ref())?;
    origin(info.origin.as_ref())?;
    // Records start at the restart point, never before it.
    if let Some(restart) = opened.restart
        && (restart == 0
            || opened
                .records
                .first()
                .is_some_and(|first| first.seq < restart))
    {
        return Err(ErrorCode::BadRequest);
    }
    validate_records(&opened.records)
}

impl AgentReply {
    pub fn validate(&self) -> Result<(), ErrorCode> {
        match self {
            Self::Opened(opened) => validate_opened(opened),
            Self::History(page) => validate_records(&page.records),
            Self::Started(info) => crate::validate_path(&info.directory),
            Self::Agents(agents)
                if agents.len() > MAX_AGENTS
                    || agents.iter().any(|agent| {
                        validate_commands(&agent.commands).is_err()
                            || agent.models.len() > MAX_AGENT_MODELS
                            || agent.models.iter().any(|model| {
                                argument(&model.id).is_err()
                                    || model.label.len() > MAX_AGENT_NAME
                                    || model.efforts.len() > MAX_MODEL_EFFORTS
                                    || model
                                        .efforts
                                        .iter()
                                        .chain(&model.default_effort)
                                        .any(|effort| argument(effort).is_err())
                            })
                    }) =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::Blob(chunk)
                if chunk.bytes.len() > MAX_BLOB_CHUNK
                    || chunk
                        .offset
                        .checked_add(chunk.bytes.len() as u64)
                        .is_none_or(|end| end > chunk.total) =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::Imports(imports) => {
                if imports.len() > MAX_IMPORTS
                    || imports.iter().any(|import| {
                        import.source.is_empty()
                            || import.source.len() > MAX_AGENT_NAME
                            || import.title.len() > MAX_LINK_TITLE
                            || import.project.len() > MAX_LINK_TITLE
                            || matches!(import.agent, AgentProvider::Unrecognized(_))
                    })
                {
                    return Err(ErrorCode::BadRequest);
                }
                imports.iter().try_for_each(|import| {
                    crate::validate_path(&import.directory)?;
                    crate::validate_path(&import.root)
                })
            }
            Self::Threads(threads)
                if threads.len() > MAX_LISTED_THREADS
                    || threads
                        .iter()
                        .any(|thread| thread.title.len() > MAX_LINK_TITLE) =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::Files(files)
                if files.len() > MAX_FOUND_FILES
                    || files.iter().any(|file| {
                        file.is_empty() || file.len() > 4096 || file.contains('\0')
                    }) =>
            {
                Err(ErrorCode::BadRequest)
            }
            Self::Statuses(statuses) => crate::agent_tools::validate_statuses(statuses),
            Self::ScheduledTasks(tasks) => crate::scheduled_tasks::validate_scheduled_tasks(tasks),
            Self::PullRequests(reply) => crate::pull_requests::validate_thread_pull_requests(reply),
            Self::Text(text) if text.len() > crate::MAX_PULL_REQUEST_REPLY => {
                Err(ErrorCode::BadRequest)
            }
            Self::Text(_)
            | Self::Agents(_)
            | Self::Files(_)
            | Self::Accepted
            | Self::Blob(_)
            | Self::ImportedAll(_)
            | Self::Threads(_) => Ok(()),
        }
    }
}
