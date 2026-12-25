//! Agent threads as sessions of a project.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use muxy_protocol::{
    AgentAccess, AgentProvider, ErrorCode, ImportSummary, ImportThread, ImportableThread,
    OperationId, ProjectDescriptor, ProjectId, ProjectIntent, ProjectMutation, ProjectPatch,
    SessionId, SessionInfo, SessionStatus, Size, StartThread, ThreadListing, ThreadSummary,
};

use super::{Registry, lock, session_directory};
use crate::ServerError;
use crate::session::SessionCommand;
use crate::thread::{Thread, discover, logo, process, t3};

/// The longest title taken from a first prompt.
const TITLE_CHARS: usize = 80;
/// A handed-off terminal's size until an app attaches and resizes it.
const TERMINAL_SIZE: Size = Size { cols: 80, rows: 24 };
/// How long a thread's agent gets to exit before its terminal continues
/// its session.
const AGENT_EXIT: std::time::Duration = std::time::Duration::from_secs(5);

impl Registry {
    /// Starts a thread as a new session of its project; an operation that
    /// already ran answers its first result again.
    pub(crate) fn start_thread(
        &self,
        request: &StartThread,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        self.start_titled_thread(request, requester, None, None, None, None)
    }

    /// Starts a thread under `title`, or the first line of its prompt, with
    /// its agent keeping its sessions in `home` if set.
    pub(super) fn start_titled_thread(
        &self,
        request: &StartThread,
        requester: Option<&crate::connection::Outbox>,
        title: Option<String>,
        home: Option<discover::AgentHome>,
        imported: Option<crate::thread::Imported>,
        maker: Option<super::children::StartedBy>,
    ) -> Result<SessionInfo, ServerError> {
        let (maker, sender) = maker.map_or((None, None), |by| (Some(by.maker), Some(by.sender)));
        let operation = self.session_operation();
        // Images the first prompt can't carry fail the start, before a
        // thread exists that would never get its prompt.
        crate::thread::check_prompt_images(&request.images)?;
        let directory = Path::new(OsStr::from_bytes(&request.directory.0));
        let directory_bytes = session_directory(directory)?;
        self.git.operations.check_session(directory)?;
        if let Some(info) =
            self.catalog
                .creation(request.operation, request.project, &directory_bytes)?
        {
            return Ok(info);
        }
        if !directory.is_dir() {
            return Err(ServerError::new(
                ErrorCode::BadPath,
                "the thread's folder does not exist",
            ));
        }
        let id = self.reserve_start()?;
        let info = SessionInfo {
            project: request.project,
            id,
            directory: directory_bytes,
        };
        let title = title
            .or_else(|| request.prompt.as_deref().map(title_of))
            .filter(|title| !title.is_empty() || request.images.is_empty())
            .unwrap_or_else(|| images_title(request.images.len()));
        // An imported thread's agent starts at its first prompt; until then
        // it is saved, as after a restart.
        let status = if imported.is_some() {
            SessionStatus::Ended
        } else {
            SessionStatus::Live
        };
        let summary = ThreadSummary {
            provider: request.agent,
            title: title.clone(),
        };
        let started = self
            .catalog
            .reserve(request.operation, &info, Some(summary))
            .and_then(|()| {
                self.threads
                    .start(info.clone(), request, title, home, imported, maker)
                    .inspect_err(|error| {
                        if let Err(failed) = self.catalog.fail_creation(request.operation, error) {
                            log::error!("thread creation failure was not saved: {failed}");
                        }
                    })
            })
            .and_then(|thread| match self.catalog.set_status(id, status) {
                Ok(()) => Ok(thread),
                Err(error) => {
                    self.threads.discard(id);
                    Err(error)
                }
            });
        lock(&self.sessions).starting.remove(&id);
        let thread = started?;
        if let Some(requester) = requester {
            requester.created_session(id);
        }
        // Other sessions start while the first prompt's images are encoded.
        drop(operation);
        let sent = match (&request.prompt, sender) {
            (Some(prompt), Some(sender)) => thread.prompt_from(prompt, sender, false),
            (Some(prompt), None) => thread.prompt_with(prompt, request.images.clone(), false),
            (None, _) => Ok(()),
        };
        if let Err(error) = sent {
            // The session exists: the thread shows why its prompt is missing.
            log::warn!("thread {:x}: first prompt failed: {error}", id.get());
            thread.warn(format!(
                "Your first message wasn't sent: {}",
                error.message()
            ));
        }
        Ok(info)
    }

    /// Files of a thread's folder matching `query`, best first.
    pub(crate) fn find_thread_files(
        &self,
        session: SessionId,
        query: &str,
        limit: u16,
    ) -> Result<Vec<String>, ServerError> {
        let directory = self.thread(session)?.directory();
        Ok(crate::thread::find::find(
            &directory,
            query,
            usize::from(limit).min(muxy_protocol::MAX_FOUND_FILES),
        ))
    }

    /// A thread session, live or saved.
    pub(crate) fn thread(&self, id: SessionId) -> Result<Arc<Thread>, ServerError> {
        if !self.can_attach(id) || !self.catalog.is_thread(id) {
            return Err(ServerError::unknown_session(id));
        }
        self.threads.get(id)
    }

    /// A piece of an image of a thread the connection may open.
    pub(crate) fn thread_image(
        &self,
        id: SessionId,
        hash: &str,
        thumbnail: bool,
        offset: u64,
    ) -> Result<muxy_protocol::BlobChunk, ServerError> {
        if !self.can_attach(id) || !self.catalog.is_thread(id) {
            return Err(ServerError::unknown_session(id));
        }
        let (bytes, total) = self.threads.read_image(id, hash, thumbnail, offset)?;
        Ok(muxy_protocol::BlobChunk {
            offset: offset.min(total),
            total,
            bytes,
        })
    }

    /// Hands a thread's conversation to a new terminal session of its
    /// project, which continues the agent's session in the agent's own
    /// interface. Returns the terminal.
    pub(crate) fn open_thread_in_terminal(
        &self,
        id: SessionId,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        let thread = self.thread(id)?;
        self.release_lost_terminal(id, &thread);
        let handing = thread.handing()?;
        let command = self.threads.terminal_command(&handing)?;
        let directory = Path::new(OsStr::from_bytes(&handing.info.directory.0));
        let terminal = self.create_with_colors(
            handing.info.project,
            OperationId::new(),
            directory,
            TERMINAL_SIZE,
            None,
            requester,
        )?;
        // Ends the terminal this made when the hand-off fails; it never ran
        // anything.
        let abandon = |error: ServerError| {
            if let Err(failed) = self.discard(terminal.id) {
                log::error!("terminal {:x} stays: {failed}", terminal.id.get());
            }
            Err(error)
        };
        let agent = match thread.hand_off(terminal.id) {
            Ok(agent) => agent,
            Err(error) => return abandon(error),
        };
        // The terminal's agent must not write to the session while the
        // thread's still does.
        if let Some(agent) = agent
            && !agent.stop_and_wait(AGENT_EXIT)
        {
            let _ = thread.take_back();
            return abandon(ServerError::new(
                ErrorCode::SpawnFailed,
                "The thread's agent didn't stop, so the conversation stays here.",
            ));
        }
        let typed = self
            .handle(terminal.id)
            .ok_or_else(|| ServerError::unknown_session(terminal.id))
            .and_then(|handle| {
                handle.send(SessionCommand::Input(format!("{command}\r").into_bytes()))
            });
        if let Err(error) = typed {
            let _ = thread.take_back();
            return abandon(error);
        }
        Ok(terminal)
    }

    /// Continues a terminal's agent as a thread: a thread's own terminal
    /// gives the conversation back to its thread; a terminal running Claude
    /// Code or Codex becomes a new thread on the agent's session. Returns
    /// the thread.
    pub(crate) fn thread_from_terminal(
        &self,
        terminal: SessionId,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        if self.catalog.is_thread(terminal) {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "this session is already an agent thread",
            ));
        }
        if let Some(id) = self
            .threads
            .index
            .handed_to(terminal)
            .filter(|id| self.catalog.is_thread(*id))
        {
            return self.take_back(id, terminal);
        }
        self.terminal_to_thread(terminal, requester)
    }

    /// Gives a thread its conversation back from `terminal`. The terminal
    /// ends only while the agent still runs in it, which must stop before
    /// the thread's starts; otherwise it is left as the user has it.
    fn take_back(&self, id: SessionId, terminal: SessionId) -> Result<SessionInfo, ServerError> {
        let thread = self.thread(id)?;
        if self.handle(terminal).is_some() && self.activity.provider(terminal).is_some() {
            // Ending keeps its screen in the session list, unlike discarding.
            self.end(terminal)?;
        }
        thread.take_back()?;
        self.catalog
            .session_info(id)
            .ok_or_else(|| ServerError::unknown_session(id))
    }

    /// Ends a terminal running Claude Code or Codex and starts a thread on
    /// the agent's session, in the agent's folder, with access "ask first"
    /// and the agent's default model: what the terminal ran with isn't known.
    fn terminal_to_thread(
        &self,
        terminal: SessionId,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        let handle = self
            .handle(terminal)
            .ok_or_else(|| ServerError::unknown_session(terminal))?;
        let provider = self
            .activity
            .provider(terminal)
            .filter(|provider| matches!(provider, AgentProvider::Claude | AgentProvider::Codex))
            .ok_or_else(|| {
                ServerError::new(
                    ErrorCode::BadRequest,
                    "Neither Claude Code nor Codex runs in this terminal.",
                )
            })?;
        let info = handle.info().clone();
        let metadata = handle.metadata();
        let directory = if metadata.directory.0.is_empty() {
            info.directory.clone()
        } else {
            metadata.directory.clone()
        };
        let cwd = Path::new(OsStr::from_bytes(&directory.0));
        let agent = process::find(&self.catalog.identity().to_string(), terminal, provider);
        let places = self.threads.session_places(agent.as_ref());
        let owned = |session: &str| self.threads.index.owner_of(session).is_some();
        let lookup = discover::Lookup {
            provider,
            cwd,
            since: agent.as_ref().and_then(|agent| agent.started),
            resumed: agent.as_ref().and_then(|agent| agent.resumed(provider)),
            owned: &owned,
        };
        let found = discover::find(&places, &lookup).map_err(|missing| {
            let name = provider.name();
            let folder = cwd.display();
            ServerError::new(
                ErrorCode::BadRequest,
                match missing {
                    discover::Missing::NotFound => format!(
                        "Couldn't find {name}'s session for {folder}. Send it a prompt first."
                    ),
                    discover::Missing::Owned(_) => format!(
                        "{name} in this terminal continues a thread's conversation; open that thread instead."
                    ),
                    discover::Missing::Ambiguous(count) => format!(
                        "{count} {name} sessions in {folder} changed since this one started; Atur can't tell which is this terminal's."
                    ),
                },
            )
        })?;
        let title = Some(title_of(
            metadata
                .title
                .trim_start_matches(|c: char| !c.is_alphanumeric()),
        ))
        .filter(|title| !title.is_empty());
        let request = StartThread {
            plan: false,
            project: info.project,
            operation: OperationId::new(),
            directory,
            agent: found.provider,
            model: None,
            access: AgentAccess::Ask,
            resume: Some(found.session),
            prompt: None,
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: None,
        };
        // Checked before the terminal ends, so a refusal leaves it running.
        self.threads.ensure_agent(found.provider)?;
        self.end(terminal)?;
        self.start_titled_thread(&request, requester, title, Some(found.home), None, None)
    }

    /// T3 Code's conversations a thread can continue, newest first, each
    /// with the thread that already continues it.
    pub(crate) fn importable_threads(&self) -> Result<Vec<ImportableThread>, ServerError> {
        let Some(database) = self.threads.t3_database() else {
            return Ok(Vec::new());
        };
        let conversations =
            t3::list(&database, muxy_protocol::MAX_IMPORTS).map_err(|error| t3_error(&error))?;
        Ok(conversations
            .into_iter()
            .filter_map(|conversation| {
                Some(ImportableThread {
                    thread: self
                        .threads
                        .continuing(&conversation.source, &conversation.native),
                    directory: session_directory(&conversation.directory()).ok()?,
                    root: session_directory(&conversation.root).ok()?,
                    title: clip(&conversation.title),
                    project: clip(&conversation.project),
                    source: conversation.source,
                    agent: conversation.agent,
                    updated: conversation.updated,
                    running: conversation.running,
                    archived: conversation.archived,
                })
            })
            .collect())
    }

    /// Continues a T3 Code conversation as a thread of `request.project`
    /// that resumes its agent session, with its earlier turns from Claude
    /// Code's session file. One already continued answers with its thread.
    pub(crate) fn import_thread(
        &self,
        request: &ImportThread,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        // Two imports of one conversation at once would both find no thread.
        static IMPORTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _importing = IMPORTING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let not_found =
            || ServerError::new(ErrorCode::BadRequest, "T3 Code has no such conversation");
        let database = self.threads.t3_database().ok_or_else(not_found)?;
        let conversation = t3::find(&database, &request.source)
            .map_err(|error| t3_error(&error))?
            .ok_or_else(not_found)?;
        if let Some(owner) = self
            .threads
            .continuing(&conversation.source, &conversation.native)
        {
            // A thread the catalog no longer has is gone: starting another
            // would leave two claiming the conversation.
            return self.catalog.session_info(owner).ok_or_else(|| {
                ServerError::new(
                    ErrorCode::UnknownSession,
                    "the thread that continues this conversation is missing",
                )
            });
        }
        let directory = conversation.directory();
        let (home, history) = match conversation.agent {
            AgentProvider::Claude => self.claude_import(&database, &conversation, &directory)?,
            _ => (
                self.threads
                    .default_home(conversation.agent)
                    .unwrap_or(discover::AgentHome::Default),
                Vec::new(),
            ),
        };
        let start = StartThread {
            plan: false,
            project: request.project,
            operation: request.operation,
            directory: session_directory(&directory)?,
            agent: conversation.agent,
            model: None,
            // T3 Code runs its agents with full access unless told otherwise.
            access: AgentAccess::Full,
            resume: Some(conversation.native),
            prompt: None,
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: None,
        };
        self.start_titled_thread(
            &start,
            requester,
            Some(clip(&conversation.title)),
            Some(home),
            Some(crate::thread::Imported {
                source: Some(conversation.source),
                history,
                fork: None,
            }),
            None,
        )
    }

    /// Starts a thread that continues from the end of the turn of `session`
    /// that holds `at_record`: the same project, folder and settings, the
    /// records up to there, and an agent that starts at its first prompt
    /// from that point of the conversation. The original is not changed.
    /// Both threads work in the same folder, so they share its files.
    pub(crate) fn fork_thread(
        &self,
        session: SessionId,
        at_record: u64,
        requester: Option<&crate::connection::Outbox>,
    ) -> Result<SessionInfo, ServerError> {
        let source = self.thread(session)?;
        self.release_lost_terminal(session, &source);
        let seed = source.fork_seed(at_record)?;
        let meta = seed.meta;
        let start = StartThread {
            project: meta.info.project,
            operation: OperationId::new(),
            directory: meta.info.directory.clone(),
            agent: meta.provider,
            model: meta.model.clone(),
            access: meta.access,
            resume: meta.agent_session.clone(),
            prompt: None,
            link: meta.link.clone(),
            effort: meta.effort.clone(),
            fast: meta.fast,
            images: Vec::new(),
            origin: None,
            plan: meta.plan,
        };
        self.start_titled_thread(
            &start,
            requester,
            Some(clip(&format!("Fork of {}", meta.title))),
            meta.home.clone(),
            Some(crate::thread::Imported {
                source: None,
                history: Vec::new(),
                fork: Some(seed.fork),
            }),
            None,
        )
    }

    /// Continues everything T3 Code has: adds its projects this server
    /// lacks, named as there and with their icons, gives a project without a
    /// logo or icon T3 Code's icon, and continues each conversation that is
    /// neither running there, archived, nor continued already, in the project
    /// whose folder holds it most closely. Threads' agents start at their
    /// first prompt.
    /// Every thread of every project, most recently active first.
    pub(crate) fn list_threads(&self) -> Vec<ThreadListing> {
        let states: std::collections::HashMap<SessionId, muxy_protocol::AgentState> = self
            .activity
            .snapshot()
            .agents
            .into_iter()
            .map(|agent| (agent.session, agent.state))
            .collect();
        let updated = self.threads.index.updated();
        let background = self.threads.background();
        let parents = self.threads.index.parents();
        let badges = self.threads.index.pull_request_badges();
        let mut threads: Vec<ThreadListing> = self
            .catalog
            .threads()
            .into_iter()
            .map(|(info, thread)| ThreadListing {
                session: info.id,
                project: info.project,
                provider: thread.provider,
                title: clip(&thread.title),
                updated: updated.get(&info.id).copied().unwrap_or(0),
                state: match states.get(&info.id) {
                    Some(
                        state @ (muxy_protocol::AgentState::Working
                        | muxy_protocol::AgentState::Blocked
                        | muxy_protocol::AgentState::Done),
                    ) => *state,
                    _ => muxy_protocol::AgentState::Idle,
                },
                background: background.get(&info.id).copied().unwrap_or(0),
                parent: parents.get(&info.id).copied(),
                pull_request: badges.get(&info.id).copied(),
            })
            .collect();
        threads.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then_with(|| b.session.cmp(&a.session))
        });
        threads.truncate(muxy_protocol::MAX_LISTED_THREADS);
        threads
    }

    pub(crate) fn import_all(&self) -> Result<ImportSummary, ServerError> {
        // Two at once would both add each missing project.
        static IMPORTING_ALL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _importing = IMPORTING_ALL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut summary = ImportSummary::default();
        let Some(database) = self.threads.t3_database() else {
            return Ok(summary);
        };
        let projects = t3::projects(&database).map_err(|error| t3_error(&error))?;
        let conversations = t3::list(&database, usize::MAX).map_err(|error| t3_error(&error))?;
        for project in &projects {
            match self.import_project(project) {
                Ok(Imported::Added) => summary.projects += 1,
                Ok(Imported::Icon) => summary.icons += 1,
                Ok(Imported::Unchanged) => {}
                Err(error) => log::warn!(
                    "T3 Code project {} not added: {error}",
                    project.root.display()
                ),
            }
        }
        let catalog = self.catalog.projects();
        for conversation in conversations {
            if conversation.archived
                || self
                    .threads
                    .continuing(&conversation.source, &conversation.native)
                    .is_some()
            {
                continue;
            }
            if conversation.running {
                summary.running += 1;
                continue;
            }
            let project = owner(&catalog, &conversation.directory(), &conversation.root)
                .unwrap_or_else(|| self.catalog.home());
            let request = ImportThread {
                project,
                operation: OperationId::new(),
                source: conversation.source.clone(),
            };
            match self.import_thread(&request, None) {
                Ok(_) => summary.threads += 1,
                Err(error) => {
                    summary.failed += 1;
                    log::warn!(
                        "T3 Code conversation {} not continued: {error}",
                        conversation.source
                    );
                }
            }
        }
        Ok(summary)
    }

    /// Adds T3 Code's `project` unless a project of this server has its
    /// folder; one that has no logo or icon gets T3 Code's icon.
    fn import_project(&self, project: &t3::Project) -> Result<Imported, ServerError> {
        let existing = self.catalog.projects();
        let directory = session_directory(&project.root)?;
        // The same folder may be spelled another way (a symlink).
        let canonical = project.root.canonicalize().ok();
        if let Some(found) = existing.iter().find(|found| {
            !found.home
                && (found.directory == directory
                    || canonical.as_ref().is_some_and(|canonical| {
                        Path::new(OsStr::from_bytes(&found.directory.0))
                            .canonicalize()
                            .is_ok_and(|other| other == *canonical)
                    }))
        }) {
            if found.logo.is_some() || found.icon.is_some() {
                return Ok(Imported::Unchanged);
            }
            let Some(icon) = project.icon.as_deref().and_then(logo::from_file) else {
                return Ok(Imported::Unchanged);
            };
            self.mutate_project(&ProjectIntent {
                operation: OperationId::new(),
                mutation: ProjectMutation::Patch {
                    project: found.id,
                    patch: ProjectPatch::Logo(Some(icon)),
                },
            })?;
            return Ok(Imported::Icon);
        }
        if !project.root.is_dir() {
            return Ok(Imported::Unchanged);
        }
        let mut descriptor =
            ProjectDescriptor::new(directory, existing.iter().map(|found| found.color.as_str()));
        if !project.title.trim().is_empty() {
            descriptor.name = clip(project.title.trim());
        }
        descriptor.logo = project.icon.as_deref().and_then(logo::from_file);
        self.mutate_project(&ProjectIntent {
            operation: OperationId::new(),
            mutation: ProjectMutation::Create(descriptor),
        })?;
        Ok(Imported::Added)
    }

    /// Where a T3 Code conversation's Claude session is, and its earlier
    /// turns: the config folder T3 Code gave its provider instance first,
    /// then the ones this server knows.
    fn claude_import(
        &self,
        database: &Path,
        conversation: &t3::Conversation,
        directory: &Path,
    ) -> Result<(discover::AgentHome, Vec<(u64, muxy_protocol::ThreadEvent)>), ServerError> {
        let mut places = self.threads.session_places(None).claude;
        if let Some(folder) = conversation
            .instance
            .as_deref()
            .and_then(|instance| t3::instance_home(database, instance))
        {
            places.retain(|place| place.folder != folder);
            places.insert(
                0,
                discover::ClaudePlace {
                    provider: AgentProvider::Claude,
                    home: discover::AgentHome::Folder(folder.clone()),
                    folder,
                },
            );
        }
        let (place, file) = places
            .iter()
            .find_map(|place| {
                t3::claude_session_file(&place.folder, directory, &conversation.native)
                    .map(|file| (place, file))
            })
            .ok_or_else(|| {
                ServerError::new(
                    ErrorCode::SavedContentUnavailable,
                    "Claude Code's session for this conversation isn't on this computer",
                )
            })?;
        let history = t3::claude_history(&file, t3::MAX_HISTORY_TURNS).unwrap_or_else(|error| {
            log::warn!("{}: earlier messages not read: {error}", file.display());
            Vec::new()
        });
        Ok((place.home.clone(), history))
    }

    /// Takes a thread's conversation back when its terminal is gone, such
    /// as after the user closed it or the server restarted without it.
    pub(crate) fn release_lost_terminal(&self, id: SessionId, thread: &Thread) {
        let Some(terminal) = thread.handed_to() else {
            return;
        };
        let alive = matches!(
            self.catalog.session_status(terminal),
            Some(SessionStatus::Live | SessionStatus::Starting)
        ) && (self.handle(terminal).is_some()
            || lock(&self.sessions).starting.contains(&terminal));
        if !alive && let Err(error) = thread.take_back() {
            log::error!("thread {:x} stays with its terminal: {error}", id.get());
        }
    }

    /// Refuses terminal requests for a thread session, which older apps send
    /// because they list it as a terminal.
    pub(crate) fn ensure_terminal(&self, id: SessionId) -> Result<(), ServerError> {
        if self.catalog.is_thread(id) {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "this session is an agent thread; update the app to open it",
            ));
        }
        Ok(())
    }

    /// Whether clients hear of agent threads: at least one agent can start.
    pub fn offers_agent_threads(&self) -> bool {
        self.threads.any_agent_available()
    }

    pub(crate) fn agent_options(&self) -> Vec<muxy_protocol::AgentOption> {
        self.threads.agents()
    }
}

/// What importing one of T3 Code's projects did.
enum Imported {
    Added,
    Icon,
    Unchanged,
}

/// The project a conversation in `directory` belongs to: the one whose
/// folder holds it most closely, else the one holding its project's `root`
/// (T3 Code keeps worktrees elsewhere).
fn owner(projects: &[ProjectDescriptor], directory: &Path, root: &Path) -> Option<ProjectId> {
    let closest = |folder: &Path| {
        projects
            .iter()
            .filter(|project| {
                !project.home && folder.starts_with(OsStr::from_bytes(&project.directory.0))
            })
            .max_by_key(|project| project.directory.0.len())
            .map(|project| project.id)
    };
    closest(directory).or_else(|| closest(root))
}

/// A title or project name of another app, cut to what a reply may carry.
fn clip(text: &str) -> String {
    let mut end = text.len().min(muxy_protocol::MAX_LINK_TITLE);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn t3_error(error: &rusqlite::Error) -> ServerError {
    ServerError::new(
        ErrorCode::HistoryUnavailable,
        format!("could not read T3 Code's conversations: {error}"),
    )
}

/// A thread's first title: the first line of its first prompt.
/// The title of a thread whose first prompt is only images.
fn images_title(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "Image".to_owned(),
        count => format!("{count} images"),
    }
}

fn title_of(prompt: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|line| !line.is_empty());
    let line = line.unwrap_or_default();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{owner, title_of};
    use muxy_protocol::{ProjectDescriptor, ServerPath};
    use std::path::Path;

    /// The closest project folder wins, then the root's, never Home.
    #[test]
    fn conversations_belong_to_the_closest_project() {
        let project = |path: &str| ProjectDescriptor::new(ServerPath(path.into()), []);
        let mut home = ProjectDescriptor::home(ServerPath(b"/home/dev".to_vec()));
        home.home = true;
        let code = project("/home/dev/code");
        let atur = project("/home/dev/code/atur");
        let projects = [home, code.clone(), atur.clone()];
        let at =
            |directory: &str, root: &str| owner(&projects, Path::new(directory), Path::new(root));
        assert_eq!(at("/home/dev/code/atur/src", "/x"), Some(atur.id));
        assert_eq!(at("/home/dev/code/aturcv", "/x"), Some(code.id));
        assert_eq!(
            at("/home/dev/.t3/worktrees/atur/a1", "/home/dev/code/atur"),
            Some(atur.id)
        );
        assert_eq!(at("/home/dev/notes", "/home/dev/notes"), None);
    }

    #[test]
    fn titles_come_from_the_first_line() {
        assert_eq!(title_of("\n  Fix the test \nmore"), "Fix the test");
        assert_eq!(title_of(&"é".repeat(100)), format!("{}…", "é".repeat(80)));
        assert_eq!(title_of(" "), "");
    }
}
