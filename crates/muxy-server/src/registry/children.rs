//! What an agent asks for as its thread, through Atur's tools
//! (`atur-term mcp`). The thread's access and place among the threads limit
//! it, whatever the agent asks.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use muxy_protocol::{
    AgentReply, AgentState, ErrorCode, GitAction, GitReply, GitRequest, OperationId,
    ProjectDescriptor, ProjectId, PromptFrom, PromptOrigin, PromptSource, SessionId,
    StartFromThread, StartThread, ThreadCall, ThreadOutcome, ThreadRef, ThreadReport, ThreadStatus,
    WorktreeAction, WorktreeIntent, WorktreeOptions,
};

use super::Registry;
use crate::ServerError;
use crate::thread::children::{Maker, Task};
use crate::thread::{FromThread, Thread, rank};

/// The thread that starts another one, and how its first prompt is marked.
pub(super) struct StartedBy {
    pub(super) maker: Maker,
    pub(super) sender: FromThread,
}

/// A thread that was deleted: nothing of it is left to wait for.
fn gone(id: SessionId) -> ThreadStatus {
    ThreadStatus {
        thread: ThreadRef {
            session: id,
            title: String::new(),
        },
        state: AgentState::Idle,
        background: 0,
        settled: true,
        reports: vec![ThreadReport {
            outcome: ThreadOutcome::Gone,
            detail: String::new(),
            reply: String::new(),
        }],
        above: false,
    }
}

fn refuse(message: impl Into<String>) -> ServerError {
    ServerError::new(ErrorCode::BadRequest, message.into())
}

impl Registry {
    /// Gives agents started from now on Atur's own tools. They connect to
    /// this server on `socket` with the `atur-term` beside its executable.
    pub fn offer_agent_tools(&self, socket: &Path) {
        let program = muxy_core::executable::current_path().map_or_else(
            |_| PathBuf::from("atur-term"),
            |path| path.with_file_name("atur-term"),
        );
        let socket = std::path::absolute(socket).unwrap_or_else(|_| socket.to_owned());
        self.threads.offer_tools(program, socket);
    }

    /// Takes up the delegated threads a stopped server left: those it
    /// interrupted report so, and reports it hadn't handed over are.
    pub fn resume_delegated_threads(&self) {
        self.threads.children.resume();
    }

    /// The user lets a thread go on with what other threads sent.
    pub(crate) fn go_on(&self, id: SessionId) -> Result<(), ServerError> {
        let thread = self.thread(id)?;
        self.release_lost_terminal(id, &thread);
        self.threads.go_on(id)
    }

    pub(crate) fn as_thread(
        &self,
        by: SessionId,
        call: ThreadCall,
    ) -> Result<AgentReply, ServerError> {
        let caller = self.thread(by)?;
        // An agent that outlived the server that started it, for as long as
        // it takes to end, or one that is being stopped.
        if !caller.runs_agent() {
            return Err(refuse(
                "This agent is no longer its thread's: the server was restarted or stopped it. Nothing was done.",
            ));
        }
        match call {
            ThreadCall::Start(start) => self.start_from_thread(by, &caller, *start),
            ThreadCall::Send { to, text, steer } => {
                if to == by {
                    return Err(refuse("A thread can't send a message to itself."));
                }
                let thread = self.thread(to)?;
                self.release_lost_terminal(to, &thread);
                // One it sets to work again counts in its tree as one that
                // is started there.
                let root = self.threads.index.root_of(to);
                let _place = (to != root && thread.would_start())
                    .then(|| self.threads.place_below(root))
                    .transpose()?;
                thread.prompt_from(&text, sender(by, &caller, PromptOrigin::Message), steer)?;
                Ok(AgentReply::Accepted)
            }
            ThreadCall::PullRequest(call) => self.pull_requests_as_thread(by, &caller, call),
            ThreadCall::Stop { child, cancel } => {
                self.thread(child)?.stop_for(by, cancel)?;
                Ok(AgentReply::Accepted)
            }
            ThreadCall::Status { threads, take } => {
                let above = self.threads.index.above(by);
                // An answer nobody waits for any more must not take a report
                // with it: the next prompt has it then.
                let at = (take && caller.works() && !self.threads.children.stopping())
                    .then(|| caller.last_record());
                let _handing = take.then(|| self.threads.children.handing());
                let statuses = threads
                    .into_iter()
                    .map(|id| match self.thread(id) {
                        Ok(thread) => Ok(ThreadStatus {
                            above: above.contains(&id),
                            ..thread.status(by, take, at)
                        }),
                        Err(error) if error.code() == ErrorCode::UnknownSession => Ok(gone(id)),
                        Err(error) => Err(error),
                    })
                    .collect::<Result<Vec<_>, ServerError>>()?;
                Ok(AgentReply::Statuses(statuses))
            }
        }
    }

    /// Starts a thread with the caller's agent, access and place in the
    /// hierarchy.
    fn start_from_thread(
        &self,
        by: SessionId,
        caller: &Arc<Thread>,
        start: StartFromThread,
    ) -> Result<AgentReply, ServerError> {
        let from = caller.caller();
        let _place = self.threads.place_for(by, from.depth)?;
        let project = self
            .catalog
            .project(start.project.unwrap_or(from.info.project))?;
        // Its own project: where the caller works, which may be a folder of
        // its own.
        let directory = if project.id == from.info.project {
            from.info.directory.clone()
        } else {
            project.directory.clone()
        };
        let same_model = start.model.is_none();
        let mut request = StartThread {
            project: project.id,
            operation: start.operation,
            directory,
            agent: from.provider,
            model: start.model.or(from.settings.model.clone()),
            access: from.settings.access,
            resume: None,
            prompt: Some(start.prompt),
            link: None,
            // Another model may not take the caller's.
            effort: start
                .effort
                .or(from.settings.effort.clone().filter(|_| same_model)),
            fast: from.settings.fast && same_model,
            images: Vec::new(),
            origin: None,
            plan: from.settings.plan,
        };
        // Before a worktree is made for nothing.
        self.threads
            .check_settings(&request, Some(&from.settings))?;
        let made = start
            .worktree
            .map(|worktree| self.worktree_for(&project, &from.info, worktree))
            .transpose()?;
        if let Some(made) = &made {
            request.project = made.id;
            request.directory = made.directory.clone();
        }
        let started_by = StartedBy {
            maker: Maker {
                thread: by,
                depth: from.depth + 1,
                task: start.child.then(Task::default),
                named: start.title.is_some(),
                settings: Some(from.settings),
            },
            sender: sender(
                by,
                caller,
                // Only a child reports back.
                if start.child {
                    PromptOrigin::Task
                } else {
                    PromptOrigin::Message
                },
            ),
        };
        let info = self
            .start_titled_thread(
                &request,
                None,
                start.title,
                from.home,
                None,
                Some(started_by),
            )
            .map_err(|error| match &made {
                Some(made) => ServerError::new(
                    error.code(),
                    format!(
                        "{}. The worktree {} was made and is the project {}.",
                        error.message(),
                        Path::new(OsStr::from_bytes(&made.directory.0)).display(),
                        made.id
                    ),
                ),
                None => error,
            })?;
        if start.child {
            caller.delegated(ThreadRef {
                session: info.id,
                title: self.threads.get(info.id)?.caller().title,
            });
        }
        Ok(AgentReply::Started(info))
    }

    /// Makes the worktree a thread starts in. Its setup commands need the
    /// user's approval, so none run.
    fn worktree_for(
        &self,
        parent: &ProjectDescriptor,
        caller: &muxy_protocol::SessionInfo,
        mut action: WorktreeAction,
    ) -> Result<ProjectDescriptor, ServerError> {
        let WorktreeAction::Create { branch, base, .. } = &mut action else {
            return Err(refuse("Only a new worktree can be made for a thread."));
        };
        // From where the caller is, when it works in the same repository.
        if base.as_deref() == Some("HEAD") && self.root_of(caller.project) == Some(parent.id) {
            *base = Some(crate::git::head(Path::new(OsStr::from_bytes(
                &caller.directory.0,
            )))?);
        }
        let options = WorktreeOptions {
            name: Some(branch.clone()),
            hooks: None,
        };
        let reply = self.git(&GitRequest {
            project: parent.id,
            action: GitAction::Worktree(WorktreeIntent {
                operation: OperationId::new(),
                action,
                options: Some(options),
            }),
        })?;
        match reply {
            GitReply::Project(project) => Ok(project),
            _ => Err(refuse("The worktree could not be made.")),
        }
    }

    /// The project itself, or the one it is a worktree of.
    fn root_of(&self, project: ProjectId) -> Option<ProjectId> {
        let project = self.catalog.project(project).ok()?;
        Some(project.parent_id.unwrap_or(project.id))
    }
}

/// How a prompt of `caller`'s agent is marked and limited.
fn sender(by: SessionId, caller: &Thread, origin: PromptOrigin) -> FromThread {
    let from = caller.caller();
    FromThread {
        rank: rank(&from.settings),
        from: PromptFrom {
            origin,
            threads: vec![PromptSource {
                session: by,
                title: from.title,
                report: 0,
            }],
        },
    }
}
