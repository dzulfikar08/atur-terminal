//! Another app's scheduled tasks (T3 Code's), read so a client can make Atur
//! Cloud automations of them. The server only reads; what an automation can't
//! hold is for the client to say.

use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::{AgentProvider, ErrorCode, ProjectId, SessionId};

/// The most tasks one [`crate::AgentReply::ScheduledTasks`] lists.
pub const MAX_SCHEDULED_TASKS: usize = 100;
/// The longest prompt it carries, in bytes: beyond what an automation takes,
/// so a cut prompt still reads as too long.
pub const MAX_SCHEDULED_PROMPT: usize = 100_000;

/// One scheduled task, as T3 Code keeps it. Webhook tokens and secrets are
/// never carried.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
#[expect(clippy::struct_excessive_bools, reason = "T3 Code's own switches")]
pub struct ScheduledTask {
    /// The other app's ID for it.
    #[n(0)]
    pub source: String,
    #[n(1)]
    pub title: String,
    #[n(2)]
    pub prompt: String,
    #[n(3)]
    pub enabled: bool,
    /// `once`, `fixed_time`, `interval`, `webhook` or one this build doesn't
    /// know.
    #[n(4)]
    pub schedule: String,
    /// `once`: when. `interval`: when the other app runs it next, which its
    /// runs are counted from. In milliseconds since 1970; `None` when
    /// unreadable or unsaid.
    #[n(5)]
    pub at: Option<u64>,
    /// `fixed_time`: the time of day, as written.
    #[n(6)]
    pub time: String,
    /// `fixed_time`: 0 is Sunday; empty means every day.
    #[n(7)]
    pub days: Vec<u8>,
    /// `interval`: milliseconds between runs.
    #[n(8)]
    pub every_ms: u64,
    /// The time zone `time` is in: the computer's.
    #[n(9)]
    pub timezone: Option<String>,
    /// When Atur would run it next, in milliseconds since 1970.
    #[n(10)]
    pub next_run: Option<u64>,
    /// `new_thread`, `fresh_session` or `continue`.
    #[n(11)]
    pub thread_mode: String,
    /// `continue`: the thread here that continues its conversation.
    #[n(12)]
    pub thread: Option<SessionId>,
    /// `root`, `worktree` or `existing_worktree`.
    #[n(13)]
    pub workspace: String,
    /// The agent's driver, such as `claudeAgent`.
    #[n(14)]
    pub driver: String,
    /// That driver as Atur runs it, when it does.
    #[n(15)]
    pub agent: Option<AgentProvider>,
    #[n(16)]
    pub model: Option<String>,
    /// Model options set to something other than the default, as `id=value`.
    #[n(17)]
    pub options: Vec<String>,
    /// `full-access`, `auto-accept-edits`, `approval-required` or another.
    #[n(18)]
    pub access: String,
    /// It runs in plan mode.
    #[n(19)]
    pub plan: bool,
    /// A script decides whether it runs.
    #[n(20)]
    pub gate: bool,
    /// It steers a running turn instead of waiting for it.
    #[n(21)]
    pub steers: bool,
    /// The other app runs Claude from a config folder Atur's new threads
    /// don't use.
    #[n(22)]
    pub own_config: Option<String>,
    /// The other app's name for its project.
    #[n(23)]
    pub project: String,
    /// The server's project its folder belongs to.
    #[n(24)]
    pub atur_project: Option<ProjectId>,
    /// Settings of the schedule this server doesn't know.
    #[n(25)]
    pub unknown: Vec<String>,
    /// `fixed_time`: its weekdays can't be read.
    #[n(26)]
    pub bad_days: bool,
    /// The folder the other app runs it in.
    #[n(27)]
    pub folder: String,
    /// Without `atur_project`: the folder of the project that only contains
    /// that folder.
    #[n(28)]
    pub outer: Option<String>,
    /// `once`: seconds `timezone` is ahead of UTC at `at`.
    #[n(29)]
    pub utc_offset: Option<i32>,
    /// `worktree`: what each new one starts from; `None` when unsaid.
    #[n(30)]
    pub base_ref: Option<String>,
    /// `worktree`: fetched from origin first.
    #[n(31)]
    pub from_origin: bool,
    /// `atur_project` is Home, which holds no worktrees.
    #[n(32)]
    pub home_project: bool,
    /// The other app runs a setup script in this project's new worktrees.
    #[n(33)]
    pub setup_script: bool,
}

pub(crate) fn validate_scheduled_tasks(tasks: &[ScheduledTask]) -> Result<(), ErrorCode> {
    let short = |text: &String| text.len() <= crate::MAX_LINK_TITLE;
    if tasks.len() > MAX_SCHEDULED_TASKS
        || tasks.iter().any(|task| {
            task.source.is_empty()
                || task.source.len() > crate::MAX_AGENT_NAME
                || task.prompt.len() > MAX_SCHEDULED_PROMPT
                || task.days.len() > 7
                || task.options.len() > 16
                || task.unknown.len() > 16
                || !task.options.iter().chain(&task.unknown).all(short)
                || ![
                    &task.title,
                    &task.schedule,
                    &task.time,
                    &task.thread_mode,
                    &task.workspace,
                    &task.driver,
                    &task.access,
                    &task.project,
                    &task.folder,
                ]
                .into_iter()
                .all(short)
                || [
                    &task.timezone,
                    &task.model,
                    &task.own_config,
                    &task.outer,
                    &task.base_ref,
                ]
                .into_iter()
                .flatten()
                .any(|text| !short(text))
        })
    {
        return Err(ErrorCode::BadRequest);
    }
    Ok(())
}
