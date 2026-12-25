//! One thread: its records, its agent, and the clients watching it.

mod children;
mod hold;
pub(crate) mod pull_requests;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atur_agent::{AgentRun, ApprovalId, QuestionId};
use atur_thread_store::{Sealed, ThreadLog};
use muxy_protocol::{
    AgentActivity, AgentDecision, AgentReply, AgentState, Approval, ApprovalResolvedEvent,
    BackgroundEvent, ChannelId, CheckpointEvent, ErrorCode, FailedOutcome, HandedOffEvent,
    LinkedEvent, MAX_THREAD_RECORDS, Message, PromptEvent, QuestionAnswer, QuestionRequest,
    QuestionResolvedEvent, ReplyBody, RequestId, RewoundEvent, SessionId, SessionStatus, TextEvent,
    ThreadEvent, ThreadInfo, ThreadLink, ThreadOpened, ThreadPage, ThreadRecord, ThreadSettings,
    TurnFinishedEvent, TurnOutcome,
};

use super::turns::{Before, Mark, Turns};
use super::{Cut, Meta, agents::Agents, convert};
use crate::ServerError;
use crate::activity::Activity;
use crate::catalog::Catalog;
use crate::connection::Outbox;
pub(crate) use children::{FromThread, Reported, rank};

/// The most record bytes in a reply; the rest follows on the channel or
/// stays in history. Frames hold 16 MiB.
const REPLY_BYTES: usize = 4 * 1024 * 1024;
/// The most a reconnecting client catches up on; further behind, it starts
/// over from the latest records.
const CATCH_UP_BYTES: usize = 8 * 1024 * 1024;
/// How long deltas are gathered into one record while the agent streams.
const GATHER: Duration = Duration::from_millis(40);
const GATHER_EVENTS: usize = 256;

/// How long an agent gets to start its own turn after background work of its
/// ended, before a settings change stops it: it starts one within
/// milliseconds, to go on with the result.
const WAKE: Duration = Duration::from_secs(3);
/// How long going back or handing over waits for the agent and its
/// background work to end.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// A thread is unloaded once nothing used it for this long.
const IDLE: Duration = Duration::from_mins(10);

pub(super) struct Context {
    pub(super) activity: Arc<Activity>,
    pub(super) catalog: Arc<Catalog>,
    pub(super) agents: Arc<Agents>,
    pub(super) index: Arc<super::Index>,
    pub(super) images: Arc<super::images::Images>,
    pub(super) work: Sender<Work>,
    /// The server's threads in use, to see who else works in a folder.
    pub(super) loaded: Weak<super::Loaded>,
    pub(super) children: Arc<super::children::Children>,
}

/// An agent event, or the record of one already handled.
enum Arrived {
    Agent(atur_agent::ThreadEvent),
    Stored(ThreadEvent),
}

/// What the threads' background worker does.
pub(super) enum Work {
    /// Compresses a thread's sealed records off its lock.
    Seal(Weak<Thread>, atur_thread_store::SealJob),
    /// Finishes the queued work and stops.
    Stop,
    /// Answers once the work queued before it is done.
    #[cfg(test)]
    Flush(Sender<()>),
}

/// What handing a thread to a terminal needs: its agent session and how it
/// ran.
#[derive(Clone, Debug)]
pub(crate) struct Handing {
    pub(crate) info: muxy_protocol::SessionInfo,
    pub(crate) provider: muxy_protocol::AgentProvider,
    pub(crate) agent_session: String,
    pub(crate) model: Option<String>,
    pub(crate) access: muxy_protocol::AgentAccess,
    /// The thread is in plan mode.
    pub(crate) plan: bool,
    pub(crate) home: Option<super::discover::AgentHome>,
}

/// Told to clients that prompt a thread whose conversation a terminal has.
const HANDED: &str = "This conversation is open in a terminal. Take it back to continue here.";

fn handed() -> ServerError {
    ServerError::new(ErrorCode::BadRequest, HANDED)
}

fn stopping() -> ServerError {
    ServerError::new(ErrorCode::BadRequest, "The agent is stopping; try again")
}

pub(crate) struct Thread {
    id: SessionId,
    me: Weak<Thread>,
    context: Context,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Thread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Thread")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// An agent that is being stopped.
enum Ending {
    Agent(Arc<AgentRun>),
    /// One of a server that was killed ([`super::orphan`]).
    Orphan,
}

struct Subscriber {
    outbox: Weak<Outbox>,
    channel: ChannelId,
}

#[allow(clippy::struct_excessive_bools, reason = "independent facts")]
struct Inner {
    folder: PathBuf,
    log: ThreadLog,
    meta: Meta,
    agent: Option<Arc<AgentRun>>,
    /// An agent that is being stopped, which nobody may hold the thread's
    /// lock for. The thread is busy until it ended: prompts wait.
    ending: Option<Ending>,
    /// Counts agent runs, so a stopped run's late events are ignored.
    generation: u64,
    /// The settings changed during a turn: the agent restarts after it.
    /// It also waits for background work, which ends with the agent.
    restart: bool,
    /// The agent took those settings meanwhile, as far as it can.
    applied: bool,
    /// A timer looks at the pending restart again.
    waiting: bool,
    /// What the agent runs in the background.
    background: BackgroundEvent,
    /// When some of it ended last, or a turn after that: the agent takes one
    /// turn for each result, so another may be about to start ([`WAKE`]).
    news: Option<Instant>,
    /// When a turn ended or the background work changed last.
    quiet: Instant,
    /// A turn runs. The state may be `Blocked` without one, by a background
    /// subagent that waits for an approval.
    turn: bool,
    /// The running turn answers no prompt of the thread's.
    unprompted: bool,
    /// The next turn that starts answers none.
    unprompted_next: bool,
    /// Prompts the agent took whose turn hasn't started: it isn't idle.
    unstarted: u32,
    /// Prompts waiting for the running turn.
    queue: Queue,
    /// What the thread knows about each turn: rewinding, copies of the
    /// folder, forks.
    turns: Turns,
    /// The commands the running agent offers, as last recorded.
    commands: Vec<muxy_protocol::AgentCommand>,
    subscribers: Vec<Subscriber>,
    pending: Vec<Approval>,
    /// Questions the agent waits for answers to.
    questions: Vec<QuestionRequest>,
    state: AgentState,
    discarded: bool,
    /// Taken out of the server's loaded threads; this copy does nothing more.
    unloaded: bool,
    last_used: Instant,
}

impl Thread {
    pub(super) fn create(folder: PathBuf, meta: Meta, context: Context) -> io::Result<Arc<Self>> {
        let log = ThreadLog::open(&folder)?;
        save_meta(&folder, &meta)?;
        context.index.update(&meta);
        Ok(Self::new(folder, log, meta, context))
    }

    pub(super) fn load(folder: PathBuf, context: Context) -> io::Result<Arc<Self>> {
        let meta: Meta = serde_json::from_slice(&fs::read(folder.join("meta.json"))?)?;
        let log = ThreadLog::open(&folder)?;
        let thread = Self::new(folder, log, meta, context);
        {
            // A turn the previous server never finished.
            let mut inner = thread.lock();
            let mut records = thread.end_open_turn(&mut inner, true);
            records.extend(thread.drop_lost_queue(&mut inner));
            let orphan = super::orphan::Orphan::left_in(&inner.folder);
            if inner.meta.background > 0 {
                records.extend(thread.withdraw_lost_approvals(&mut inner));
                inner.background.count = inner.meta.background;
                if orphan.is_none() {
                    records.extend(thread.background_stopped(&mut inner, false));
                }
            }
            if let Some(orphan) = orphan {
                thread.end_orphan(&mut inner, orphan);
            }
            if !records.is_empty() {
                thread.save(&inner);
            }
            thread.publish(&mut inner, &records);
        }
        Ok(thread)
    }

    fn new(folder: PathBuf, log: ThreadLog, meta: Meta, context: Context) -> Arc<Self> {
        let turns = Turns::load(&folder);
        Arc::new_cyclic(|me| Self {
            id: meta.info.id,
            me: me.clone(),
            context,
            inner: Mutex::new(Inner {
                folder,
                log,
                meta,
                agent: None,
                ending: None,
                generation: 0,
                restart: false,
                applied: false,
                waiting: false,
                background: BackgroundEvent::default(),
                news: None,
                quiet: Instant::now(),
                turn: false,
                unprompted: false,
                unprompted_next: false,
                unstarted: 0,
                queue: Queue::default(),
                turns,
                commands: Vec::new(),
                subscribers: Vec::new(),
                pending: Vec::new(),
                questions: Vec::new(),
                state: AgentState::Idle,
                discarded: false,
                unloaded: false,
                last_used: Instant::now(),
            }),
        })
    }

    /// The thread's state, for something a client or the agent did.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        let mut inner = self.peek();
        inner.last_used = Instant::now();
        inner
    }

    /// The thread's state, without counting as use.
    fn peek(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the agent unless it runs, continuing the agent's session.
    pub(crate) fn ensure_agent(self: &Arc<Self>) -> Result<(), ServerError> {
        let mut inner = self.lock();
        self.ensure_agent_locked(&mut inner)
    }

    fn ensure_agent_locked(self: &Arc<Self>, inner: &mut Inner) -> Result<(), ServerError> {
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.agent.is_some() {
            return Ok(());
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if inner.ending.is_some() {
            return Err(stopping());
        }
        if self.context.agents.stopping() {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "the server is stopping",
            ));
        }
        let meta = &inner.meta;
        let mut spec = self.spec(meta)?;
        // After a rewind, or in a fork: the session goes on only up to the
        // end of a turn, until its first turn started.
        if let Some(cut) = &meta.cut {
            spec.resume_at = Some(cut.token.clone());
            spec.fork = cut.fork;
        }
        let missing = self.context.agents.add_tools(&mut spec, self.id);
        let (agent, events) = AgentRun::start(&spec).map_err(|error| {
            ServerError::new(
                ErrorCode::SpawnFailed,
                format!("could not start {}: {error}", meta.provider.name()),
            )
        })?;
        inner.generation += 1;
        inner.unstarted = 0;
        inner.news = None;
        inner.turn = false;
        inner.unprompted_next = false;
        let generation = inner.generation;
        let thread = Arc::downgrade(self);
        // For the next server, should this one be killed. Before the agent
        // gets a prompt: without one it exits when its input closes.
        if let Some(process) = agent.with_pid(super::orphan::ProcessId::of).flatten()
            && let Err(error) = super::orphan::note(&inner.folder, process)
        {
            log::error!("thread {:x}: agent not noted: {error}", self.id.get());
        }
        std::thread::Builder::new()
            .name(format!("thread-{:x}", self.id.get()))
            .spawn(move || {
                if let Some(thread) = missing.is_some().then(|| thread.upgrade()).flatten() {
                    let warning = missing.map(atur_agent::ThreadEvent::Warning);
                    thread.record(warning.into_iter().collect(), generation);
                }
                pump(&thread, generation, &events);
            })
            .map_err(|error| ServerError::new(ErrorCode::SpawnFailed, error.to_string()))?;
        inner.agent = Some(Arc::new(agent));
        if self.context.catalog.session_status(self.id) != Some(SessionStatus::Live)
            && let Err(error) = self.context.catalog.restore_live(self.id)
        {
            log::error!("thread {:x} stays listed as ended: {error}", self.id.get());
        }
        self.report(inner, false);
        Ok(())
    }

    /// How the thread's agent starts with its settings.
    fn spec(&self, meta: &Meta) -> Result<atur_agent::AgentSpec, ServerError> {
        self.context.agents.spec(
            meta.provider,
            PathBuf::from(OsStr::from_bytes(&meta.info.directory.0)),
            &meta.settings(),
            meta.agent_session.clone(),
            meta.home.clone(),
        )
    }

    #[cfg(test)]
    pub(crate) fn prompt(self: &Arc<Self>, text: &str) -> Result<(), ServerError> {
        self.prompt_with(text, Vec::new(), false)
    }

    /// Sends a prompt with images, or queues it while a turn runs; `steer`
    /// sends it into the running turn instead. Each image's type is read
    /// from its bytes; it is kept for the transcript and given to the agent
    /// as sent.
    pub(crate) fn prompt_with(
        self: &Arc<Self>,
        text: &str,
        images: Vec<muxy_protocol::PromptImage>,
        steer: bool,
    ) -> Result<(), ServerError> {
        self.prompt_as(text, images, steer, None)
    }

    /// [`Thread::prompt_with`], from the user or another thread.
    fn prompt_as(
        self: &Arc<Self>,
        text: &str,
        images: Vec<muxy_protocol::PromptImage>,
        steer: bool,
        sender: Option<FromThread>,
    ) -> Result<(), ServerError> {
        check_prompt_images(&images)?;
        let images: Vec<atur_agent::PromptImage> = images
            .into_iter()
            .filter_map(|image| {
                // Checked above.
                let media_type = muxy_protocol::sniff_image_type(&image.data)?;
                Some(atur_agent::PromptImage {
                    media_type: media_type.to_owned(),
                    data: image.data,
                })
            })
            .collect();
        let shown = if images.is_empty() {
            Vec::new()
        } else {
            // Encoded before the lock is taken: it takes a while.
            let folder = {
                let inner = self.peek();
                if inner.discarded {
                    return Err(ServerError::unknown_session(self.id));
                }
                // Not encoded at all for a queue that can't take it.
                if !steer && (busy(&inner) || !inner.queue.prompts.is_empty()) {
                    queue_room(&inner, text, &images)?;
                }
                inner.folder.clone()
            };
            images
                .iter()
                .enumerate()
                .map(|(index, image)| {
                    self.context
                        .images
                        .prompt_image(&folder, format!("prompt-image-{index}"), &image.data)
                        .map_err(|error| {
                            ServerError::new(
                                ErrorCode::BadRequest,
                                format!("Atur could not read an image: {error}"),
                            )
                        })
                })
                .collect::<Result<Vec<_>, ServerError>>()?
        };
        let prompt = atur_agent::UserPrompt {
            text: text.to_owned(),
            images,
        };
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if let Some(sender) = &sender {
            Self::check_sender(&inner, sender)?;
        }
        let from = sender.map(|sender| sender.from);
        let held = hold::held(&inner).is_some();
        if from.is_none() {
            hold::release_queue(&mut inner);
        }
        // What another thread sends waits while the user held the thread.
        let waits = held && from.is_some();
        // An agent that is being stopped takes no steer: it waits like any other.
        let steer = steer && inner.ending.is_none() && !waits;
        let (records, sent) = if steer && busy(&inner) {
            self.steer_locked(&mut inner, prompt, shown, from.clone())
        } else if steer {
            // No turn to steer: it runs now, past a queue the user stopped,
            // which stays stopped.
            self.start_prompt(&mut inner, prompt, shown, from.clone())
        } else if waits || busy(&inner) || !inner.queue.prompts.is_empty() {
            queue_room(&inner, text, &prompt.images)?;
            // Sending again resumes a queue the user stopped; another
            // thread's message does not.
            if from.is_none() || inner.queue.prompts.is_empty() {
                inner.queue.paused = waits;
            }
            inner.queue.next += 1;
            let id = inner.queue.next;
            // What waited for the user goes after what the user says.
            let place = hold::place(&inner, held && from.is_none());
            let queued = Queued {
                id,
                prompt,
                shown,
                from: from.clone(),
            };
            inner.queue.prompts.insert(place, queued);
            let mut records: Vec<ThreadRecord> =
                self.queue_changed(&mut inner).into_iter().collect();
            records.extend(self.run_queue(&mut inner));
            (records, Ok(()))
        } else {
            inner.queue.paused = false;
            self.start_prompt(&mut inner, prompt, shown, from.clone())
        };
        if let Some(from) = &from {
            self.task_begins(&mut inner, from, sent.is_ok());
        }
        self.publish(&mut inner, &records);
        sent
    }

    /// What a turn that starts now needs to be rewound to later: where the
    /// conversation stands and a copy of the folder. `None` for an agent
    /// that can't rewind.
    fn turn_begins(&self, inner: &mut Inner) -> Option<Beginning> {
        if !super::agents::rewind_supported(inner.meta.provider) {
            return None;
        }
        let before = inner.turns.before_next(inner.meta.agent_session.is_some());
        inner.turns.gap = false;
        let number = inner.turns.next;
        inner.turns.next += 1;
        let snapshot = self.copy_folder(
            inner,
            &crate::git::checkpoint::turn_reference(self.id, number),
        );
        Some(Beginning {
            before,
            snapshot,
            number,
        })
    }

    /// Saves the thread's folder under `reference`, unless it is no Git
    /// checkout or was too slow to save before.
    fn copy_folder(&self, inner: &mut Inner, reference: &str) -> Option<String> {
        use crate::git::checkpoint::{SAVE_LIMIT, Skipped, save};
        if inner.turns.too_slow {
            return None;
        }
        match save(
            &directory_of(&inner.meta),
            &inner.folder.join(INDEX),
            reference,
            SAVE_LIMIT,
        ) {
            Ok(_) => Some(reference.to_owned()),
            Err(Skipped::NotGit) => None,
            Err(Skipped::Slow) => {
                log::warn!(
                    "thread {:x}: saving the folder took over {SAVE_LIMIT:?}; it is not saved again until the server restarts",
                    self.id.get()
                );
                inner.turns.too_slow = true;
                None
            }
            Err(Skipped::Failed(message)) => {
                log::warn!(
                    "thread {:x}: could not save the folder: {message}",
                    self.id.get()
                );
                None
            }
        }
    }

    /// Keeps what a turn began with, under the prompt's record number, and
    /// tells the apps what can be done with the prompt.
    fn turn_recorded(
        &self,
        inner: &mut Inner,
        prompt: u64,
        beginning: Beginning,
    ) -> Option<ThreadRecord> {
        inner.turns.marks.push(Mark {
            prompt,
            number: beginning.number,
            before: beginning.before,
            snapshot: beginning.snapshot,
            end: None,
        });
        self.save_turns(inner);
        let event = checkpoint_of(inner.turns.marks.last()?);
        self.append(inner, ThreadEvent::Checkpoint(event))
    }

    /// The turn that just finished: its end, when the agent named one,
    /// makes it a place to fork from. A turn of the agent's own belongs to
    /// the last prompt: the conversation now ends after it, or somewhere
    /// unnamed.
    fn turn_ended(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let token = inner.turns.pending_end.take();
        if inner.unprompted && inner.unstarted > 0 {
            // The last mark is of a prompt that waited for this turn.
            return Vec::new();
        }
        let Some(mark) = inner.turns.marks.last_mut() else {
            return Vec::new();
        };
        if mark.end == token {
            return Vec::new();
        }
        mark.end = token;
        let event = checkpoint_of(mark);
        self.save_turns(inner);
        self.append(inner, ThreadEvent::Checkpoint(event))
            .into_iter()
            .collect()
    }

    fn save_turns(&self, inner: &Inner) {
        if let Err(error) = inner.turns.save(&inner.folder) {
            log::error!("thread {:x}: turns: {error}", self.id.get());
        }
    }

    /// Takes the conversation back to just before the prompt `prompt` (its
    /// record number) and, with `text`, sends an edited prompt from there.
    /// With `restore_files` the folder's files go back to how they were
    /// before that prompt, after how they are now was saved. Refused while
    /// the agent works, with prompts waiting, or when the turn's
    /// [`CheckpointEvent`] doesn't allow it. The records stay: clients hide
    /// what the [`ThreadEvent::Rewound`] record covers.
    pub(crate) fn rewind(
        self: &Arc<Self>,
        prompt: u64,
        restore_files: bool,
        text: Option<String>,
    ) -> Result<(), ServerError> {
        // Before this thread's lock is taken: the other threads' locks are
        // taken one at a time, never while holding another's.
        if restore_files {
            self.refuse_while_another_works_in_the_folder()?;
        }
        let inner = self.lock();
        let mark = self.mark_to_rewind_to(&inner, prompt)?;
        // What runs in the background ends first: it must not write to the
        // files meanwhile. Without a copy to restore nothing is stopped.
        let (mut inner, stopped) = if restore_files && mark.snapshot.is_none() {
            (inner, None)
        } else {
            self.end_background(inner)?
        };
        let result = self.rewind_locked(&mut inner, &mark, stopped, restore_files, text);
        if let Some(clean) = stopped {
            self.after_background(&mut inner, clean);
        }
        result
    }

    /// The turn of the prompt `prompt`, if the thread can go back to before
    /// it now.
    fn mark_to_rewind_to(&self, inner: &Inner, prompt: u64) -> Result<Mark, ServerError> {
        let refuse = |message: &str| ServerError::new(ErrorCode::BadRequest, message);
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if !super::agents::rewind_supported(inner.meta.provider) {
            return Err(ServerError::new(
                ErrorCode::Unsupported,
                "This agent can't go back to an earlier message",
            ));
        }
        if busy(inner) {
            return Err(refuse("The agent is working: stop it first"));
        }
        if !inner.queue.prompts.is_empty() {
            return Err(refuse("Remove the queued messages first"));
        }
        let Some(mark) = inner.turns.find(prompt).cloned() else {
            return Err(refuse("That message can't be gone back to"));
        };
        if mark.before == Before::Unknown {
            return Err(refuse(
                "The conversation before that message isn't known, so it can't be gone back to",
            ));
        }
        Ok(mark)
    }

    fn rewind_locked(
        self: &Arc<Self>,
        inner: &mut Inner,
        mark: &Mark,
        stopped: Option<bool>,
        restore_files: bool,
        text: Option<String>,
    ) -> Result<(), ServerError> {
        if restore_files && stopped == Some(false) {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "The agent's background work may still be running and change files, so they were not restored",
            ));
        }
        // Files first: nothing else changes when they can't be restored.
        let (saved, not_restored) = if restore_files {
            self.restore_files_before(inner, mark)?
        } else {
            (None, Vec::new())
        };
        let previous = (inner.meta.agent_session.clone(), inner.meta.cut.clone());
        match mark.before.clone() {
            Before::Start => {
                // A session of its own again, from nothing.
                inner.meta.agent_session = None;
                inner.meta.cut = None;
            }
            Before::At(token) => {
                // A thread that is a fork not yet started must not cut the
                // original's session.
                let fork = inner.meta.cut.as_ref().is_some_and(|cut| cut.fork);
                inner.meta.cut = Some(Cut { token, fork });
            }
            Before::Unknown => {}
        }
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            (inner.meta.agent_session, inner.meta.cut) = previous;
            let kept = saved.map_or(String::new(), |saved| {
                format!(" Your files were restored; how they were is kept as {saved}.")
            });
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                format!("Atur could not save the thread: {error}.{kept}"),
            ));
        }
        self.context.index.update(&inner.meta);
        inner.turns.rewind_to(mark.prompt);
        inner.turns.gap = false;
        self.save_turns(inner);
        retire_agent(inner);
        let mut records: Vec<ThreadRecord> = self
            .append(
                inner,
                ThreadEvent::Rewound(RewoundEvent {
                    to: mark.prompt,
                    files: restore_files,
                    saved,
                    not_restored: not_restored
                        .into_iter()
                        .take(muxy_protocol::MAX_NOT_RESTORED)
                        .collect(),
                }),
            )
            .into_iter()
            .collect();
        records.extend(self.background_stopped(inner, stopped.unwrap_or(true)));
        let sent = match text {
            Some(text) => {
                let (started, sent) = self.start_prompt(
                    inner,
                    atur_agent::UserPrompt {
                        text,
                        images: Vec::new(),
                    },
                    Vec::new(),
                    None,
                );
                records.extend(started);
                sent
            }
            None => Ok(()),
        };
        self.save(inner);
        self.publish(inner, &records);
        sent
    }

    /// Restores the folder's files to how they were before the turn of
    /// `mark`. Returns where the files from before are kept, and the paths
    /// left as they are.
    fn restore_files_before(
        &self,
        inner: &Inner,
        mark: &Mark,
    ) -> Result<(Option<String>, Vec<String>), ServerError> {
        let Some(target) = &mark.snapshot else {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "The files from before that message weren't saved",
            ));
        };
        let restored = crate::git::checkpoint::restore(
            &directory_of(&inner.meta),
            &inner.folder.join(INDEX),
            &inner.folder.join(RESTORE_INDEX),
            target,
            &crate::git::checkpoint::safety_reference(self.id, mark.number, now_millis()),
        )
        .map_err(|error| ServerError::new(ErrorCode::BadRequest, error.message()))?;
        Ok((Some(restored.saved), restored.left))
    }

    /// Puts the folder's files back to how they were in the copy `saved`,
    /// such as the one a [`ThreadEvent::Rewound`] names: how they were before
    /// that restore. How they are now is saved first, under a reference of
    /// its own. The conversation is not touched; a warning record tells what
    /// was done.
    pub(crate) fn restore_saved(&self, saved: &str) -> Result<(), ServerError> {
        let refuse = |message: &str| ServerError::new(ErrorCode::BadRequest, message);
        self.refuse_while_another_works_in_the_folder()?;
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if changes_files(&inner) {
            return Err(refuse(
                "The agent or a subagent of it is working: stop it or wait for it first",
            ));
        }
        if !crate::git::checkpoint::is_copy_of(self.id, saved) {
            return Err(refuse("Those files were not saved by this thread"));
        }
        let now = now_millis();
        let restored = crate::git::checkpoint::restore(
            &directory_of(&inner.meta),
            &inner.folder.join(INDEX),
            &inner.folder.join(RESTORE_INDEX),
            saved,
            &crate::git::checkpoint::undo_reference(self.id, now),
        )
        .map_err(|error| ServerError::new(ErrorCode::BadRequest, error.message()))?;
        let mut text = format!(
            "Files put back as they were before the last go back ({} written, {} deleted). How they were just before is kept as {}.",
            restored.written, restored.deleted, restored.saved
        );
        if !restored.left.is_empty() {
            text = format!("{text} Left as they are: {}.", restored.left.join(", "));
        }
        let records: Vec<ThreadRecord> = self
            .append(&mut inner, ThreadEvent::Warning(TextEvent { text }))
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// Refuses a restore of files while another thread that works in the
    /// same folder (or one inside it, or around it) has its agent running:
    /// its files would change under the restore.
    fn refuse_while_another_works_in_the_folder(&self) -> Result<(), ServerError> {
        let Some(loaded) = self.context.loaded.upgrade() else {
            return Ok(());
        };
        let others: Vec<Arc<Thread>> = loaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(id, _)| **id != self.id)
            .map(|(_, thread)| Arc::clone(thread))
            .collect();
        let canonical = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
        let mine = canonical(self.directory());
        let working = others.iter().any(|other| {
            let theirs = canonical(other.directory());
            (theirs.starts_with(&mine) || mine.starts_with(&theirs)) && changes_files(&other.peek())
        });
        if working {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "Another thread is working in this folder: wait for it or stop it first",
            ));
        }
        Ok(())
    }

    /// What a fork of this thread takes from it: the details, and the
    /// records up to the end of the turn that holds `at_record`, without
    /// what a rewind hid. Refused while the agent works, and for a turn
    /// that did not end cleanly.
    pub(crate) fn fork_seed(&self, at_record: u64) -> Result<ForkSeed, ServerError> {
        let refuse = |message: &str| ServerError::new(ErrorCode::BadRequest, message);
        let inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if !super::agents::rewind_supported(inner.meta.provider) {
            return Err(ServerError::new(
                ErrorCode::Unsupported,
                "This agent can't continue from an earlier message",
            ));
        }
        if busy(&inner) {
            return Err(refuse("The agent is working: wait for it to finish"));
        }
        if inner.meta.agent_session.is_none() {
            return Err(refuse("The agent has no conversation to continue yet"));
        }
        let Some(mark) = inner.turns.holding(at_record).cloned() else {
            return Err(refuse("That reply can't be continued from"));
        };
        let Some(token) = mark.end.clone() else {
            return Err(refuse(
                "That reply's turn did not end cleanly, so it can't be continued from",
            ));
        };
        let all = read_all(&inner.log).map_err(|error| super::storage(&error))?;
        // The last end before the next prompt: turns the agent started by
        // itself belong to the prompt before them, and `token` names the end
        // of the last.
        let end = all
            .iter()
            .filter(|record| record.seq > mark.prompt)
            .take_while(
                |record| !matches!(&record.event, ThreadEvent::Prompt(prompt) if !prompt.steer),
            )
            .filter(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
            .last()
            .map(|record| record.seq)
            .ok_or_else(|| refuse("That reply's turn has not finished"))?;
        if at_record > end {
            return Err(refuse("That reply's turn has not finished"));
        }
        let hidden: Vec<(u64, u64)> = all
            .iter()
            .filter(|record| record.seq <= end)
            .filter_map(|record| match &record.event {
                ThreadEvent::Rewound(rewound) => Some((rewound.to, record.seq)),
                _ => None,
            })
            .collect();
        let records = all
            .into_iter()
            .filter(|record| record.seq <= end)
            .filter(|record| {
                !hidden
                    .iter()
                    .any(|(to, at)| (*to..*at).contains(&record.seq))
            })
            .filter(|record| continues_in_a_fork(&record.event))
            .map(|record| (record.seq, record.time, record.event))
            .collect();
        let marks = inner
            .turns
            .marks
            .iter()
            .filter(|kept| kept.prompt <= mark.prompt)
            .cloned()
            .collect();
        Ok(ForkSeed {
            meta: inner.meta.clone(),
            fork: Fork {
                token,
                marks,
                records,
            },
        })
    }

    /// Records what a fork takes from its original, before its agent starts:
    /// the records, a checkpoint for each turn (without a copy of the
    /// folder: those are the original's), and the images they show.
    pub(super) fn record_fork(&self, fork: Fork) -> io::Result<()> {
        let mut inner = self.lock();
        let mut hashes = std::collections::HashSet::new();
        let mut marks = Vec::new();
        for (old, time, event) in fork.records {
            match &event {
                ThreadEvent::Image(image) => {
                    hashes.insert(image.hash.clone());
                }
                ThreadEvent::Prompt(prompt) => {
                    hashes.extend(prompt.images.iter().map(|image| image.hash.clone()));
                }
                _ => {}
            }
            let record = inner.log.push(time, event)?;
            inner.meta.updated = inner.meta.updated.max(time);
            if let Some(original) = fork.marks.iter().find(|mark| mark.prompt == old) {
                let mark = Mark {
                    prompt: record.seq,
                    number: inner.turns.next,
                    before: original.before.clone(),
                    snapshot: None,
                    end: original.end.clone(),
                };
                inner.turns.next += 1;
                inner
                    .log
                    .push(time, ThreadEvent::Checkpoint(checkpoint_of(&mark)))?;
                marks.push(mark);
            }
        }
        inner.turns.marks = marks;
        self.context.images.share(&inner.folder, &hashes)?;
        inner.turns.save(&inner.folder)?;
        inner.meta.updated = inner.meta.updated.max(now_millis());
        self.save(&inner);
        Ok(())
    }

    /// Records a warning for the thread's apps.
    pub(crate) fn warn(&self, text: String) {
        let mut inner = self.lock();
        let records: Vec<ThreadRecord> = self
            .append(&mut inner, ThreadEvent::Warning(TextEvent { text }))
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
    }

    /// Records a prompt and gives it to the agent, starting the agent if
    /// none runs; a prompt the agent can't take is recorded as a failed
    /// turn.
    fn start_prompt(
        self: &Arc<Self>,
        inner: &mut Inner,
        prompt: atur_agent::UserPrompt,
        shown: Vec<muxy_protocol::ImageEvent>,
        from: Option<muxy_protocol::PromptFrom>,
    ) -> (Vec<ThreadRecord>, Result<(), ServerError>) {
        let given = children::given(&prompt, from.as_ref());
        hold::prompted(inner, from.as_ref());
        let mut records = Vec::new();
        // Before the agent sees the prompt: the files as they are now.
        let beginning = self.turn_begins(inner);
        let prompt_record = self.append(
            inner,
            ThreadEvent::Prompt(PromptEvent {
                // The agent gets all of it; the record keeps what apps accept.
                text: convert::cut_to(prompt.text, muxy_protocol::MAX_EVENT_TEXT),
                images: shown,
                steer: false,
                from,
            }),
        );
        if let Some(record) = prompt_record {
            let seq = record.seq;
            records.push(record);
            if let Some(beginning) = beginning {
                records.extend(self.turn_recorded(inner, seq, beginning));
            }
        }
        let mut sent = self.send_prompt(inner, given.clone());
        if sent.is_err() && !inner.discarded {
            // The agent may have exited before its exit was recorded.
            inner.generation += 1;
            inner.agent = None;
            records.extend(self.background_stopped(inner, false));
            sent = self.send_prompt(inner, given);
        }
        if let Err(error) = &sent {
            records.extend(self.failed_turn(inner, error));
        }
        (records, sent)
    }

    /// A turn that ended before it started: every turn that ends also
    /// started, as the adapters report it.
    fn failed_turn(&self, inner: &mut Inner, error: &ServerError) -> Vec<ThreadRecord> {
        let mut records = Vec::new();
        records.extend(self.append(
            inner,
            ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
        ));
        records.extend(self.append(
            inner,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Failed(FailedOutcome {
                    reason: error.message().to_owned(),
                }),
            }),
        ));
        records
    }

    /// Records a prompt and gives it to the running turn.
    fn steer_locked(
        self: &Arc<Self>,
        inner: &mut Inner,
        prompt: atur_agent::UserPrompt,
        shown: Vec<muxy_protocol::ImageEvent>,
        from: Option<muxy_protocol::PromptFrom>,
    ) -> (Vec<ThreadRecord>, Result<(), ServerError>) {
        let given = children::given(&prompt, from.as_ref());
        // An agent that died before its exit was recorded takes no steer:
        // the prompt starts a new one instead.
        let alive = inner
            .agent
            .as_ref()
            .is_some_and(|agent| agent.steer(given).is_ok());
        if !alive {
            inner.generation += 1;
            inner.agent = None;
            let mut records = self.background_stopped(inner, false);
            let (started, sent) = self.start_prompt(inner, prompt, shown, from);
            records.extend(started);
            return (records, sent);
        }
        let mut records = Vec::new();
        records.extend(self.append(
            inner,
            ThreadEvent::Prompt(PromptEvent {
                text: convert::cut_to(prompt.text.clone(), muxy_protocol::MAX_EVENT_TEXT),
                images: shown,
                steer: true,
                from,
            }),
        ));
        // An ACP agent stops the turn and runs the steer as a turn of its
        // own; the others read it within the turn.
        if inner.meta.provider == muxy_protocol::AgentProvider::Antigravity {
            inner.unstarted += 1;
        }
        (records, Ok(()))
    }

    /// Sends the next queued prompt once no turn runs, unless the user
    /// stopped the queue.
    fn run_queue(self: &Arc<Self>, inner: &mut Inner) -> Vec<ThreadRecord> {
        if inner.queue.paused
            || inner.discarded
            || inner.meta.terminal.is_some()
            || busy(inner)
            || inner.queue.prompts.is_empty()
            || (inner.queue.prompts[0].from.is_some() && hold::held(inner).is_some())
        {
            return Vec::new();
        }
        let next = inner.queue.prompts.remove(0);
        let mut records: Vec<ThreadRecord> = self.queue_changed(inner).into_iter().collect();
        let (sent_records, sent) = self.start_prompt(inner, next.prompt, next.shown, next.from);
        records.extend(sent_records);
        if sent.is_err() && !inner.queue.prompts.is_empty() {
            // The rest waits for the user rather than failing in turn.
            inner.queue.paused = true;
            records.extend(self.queue_changed(inner));
        }
        records
    }

    /// Records the queue as it is now, and keeps its size in `meta.json` so
    /// a restarted server knows what it lost.
    fn queue_changed(&self, inner: &mut Inner) -> Option<ThreadRecord> {
        let queued = inner.queue.prompts.len();
        if queued != inner.meta.queued {
            inner.meta.queued = queued;
            self.save(inner);
        }
        self.append(inner, ThreadEvent::Queue(queue_event(inner)))
    }

    /// Prompts a server that stopped left queued are gone: the queue is
    /// emptied and the user told.
    fn drop_lost_queue(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let lost = inner.meta.queued;
        if lost == 0 {
            return Vec::new();
        }
        let mut records: Vec<ThreadRecord> = self.queue_changed(inner).into_iter().collect();
        records.extend(self.append(
            inner,
            ThreadEvent::Warning(TextEvent {
                text: format!(
                    "{lost} queued message{} weren't sent: the server restarted",
                    if lost == 1 { "" } else { "s" }
                ),
            }),
        ));
        records
    }

    /// Edits, removes or sends now a queued prompt.
    pub(crate) fn queued(
        self: &Arc<Self>,
        id: u64,
        action: muxy_protocol::QueueAction,
    ) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        let Some(index) = inner
            .queue
            .prompts
            .iter()
            .position(|queued| queued.id == id)
        else {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "that message is no longer queued",
            ));
        };
        let (records, result) = match action {
            muxy_protocol::QueueAction::Edit(text) => {
                if text.trim().is_empty() && inner.queue.prompts[index].prompt.images.is_empty() {
                    return Err(ServerError::new(
                        ErrorCode::BadRequest,
                        "a message needs text or an image",
                    ));
                }
                let others: usize = inner
                    .queue
                    .prompts
                    .iter()
                    .filter(|other| other.id != id)
                    .map(|other| other.prompt.text.len())
                    .sum();
                if others + text.len() > MAX_QUEUED_TEXT_BYTES {
                    return Err(ServerError::new(
                        ErrorCode::BadRequest,
                        "the queue is full: wait for the agent, or remove a queued message",
                    ));
                }
                inner.queue.prompts[index].prompt.text = text;
                (self.queue_changed(&mut inner).into_iter().collect(), Ok(()))
            }
            muxy_protocol::QueueAction::Remove => {
                inner.queue.prompts.remove(index);
                (self.queue_changed(&mut inner).into_iter().collect(), Ok(()))
            }
            muxy_protocol::QueueAction::Send => {
                if inner.meta.terminal.is_some() {
                    return Err(handed());
                }
                let queued = inner.queue.prompts.remove(index);
                inner.queue.paused = false;
                hold::release(&mut inner);
                if inner.ending.is_some() {
                    // The next to run, once the agent ended.
                    inner.queue.prompts.insert(0, queued);
                    let records: Vec<ThreadRecord> =
                        self.queue_changed(&mut inner).into_iter().collect();
                    self.publish(&mut inner, &records);
                    return Ok(());
                }
                let mut records: Vec<ThreadRecord> =
                    self.queue_changed(&mut inner).into_iter().collect();
                let (sent_records, sent) = if busy(&inner) {
                    self.steer_locked(&mut inner, queued.prompt, queued.shown, queued.from)
                } else {
                    self.start_prompt(&mut inner, queued.prompt, queued.shown, queued.from)
                };
                records.extend(sent_records);
                (records, sent)
            }
        };
        self.publish(&mut inner, &records);
        result
    }

    fn send_prompt(
        self: &Arc<Self>,
        inner: &mut Inner,
        prompt: atur_agent::UserPrompt,
    ) -> Result<(), ServerError> {
        self.ensure_agent_locked(inner)?;
        inner
            .agent
            .as_ref()
            .ok_or_else(|| ServerError::unknown_session(self.id))?
            .submit(prompt)
            .map_err(|error| {
                ServerError::new(
                    ErrorCode::SpawnFailed,
                    format!("the agent stopped: {error}"),
                )
            })?;
        inner.unstarted += 1;
        Ok(())
    }

    /// Stops the running turn; the queue waits until the user sends again.
    /// What the agent runs in the background goes on, and the agent starts a
    /// turn when it ends. What other threads send waits for the user too.
    pub(crate) fn interrupt(&self) -> Result<(), ServerError> {
        let mut inner = self.lock();
        hold::hold(&mut inner, muxy_protocol::HeldReason::Stopped);
        self.save(&inner);
        if !inner.queue.prompts.is_empty() && !inner.queue.paused {
            inner.queue.paused = true;
            let records: Vec<ThreadRecord> = self.queue_changed(&mut inner).into_iter().collect();
            self.publish(&mut inner, &records);
        }
        interrupt_agent(&inner)
    }

    pub(crate) fn answer(
        &self,
        approval: &str,
        decision: AgentDecision,
    ) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        let Some(position) = inner.pending.iter().position(|a| a.id == approval) else {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "approval no longer waiting",
            ));
        };
        let answer = convert::decision(decision)
            .ok_or_else(|| ServerError::new(ErrorCode::Unsupported, "unknown decision"))?;
        let agent = inner
            .agent
            .as_ref()
            .ok_or_else(|| ServerError::new(ErrorCode::BadRequest, "approval no longer waiting"))?;
        agent
            .answer(&ApprovalId(approval.to_owned()), answer)
            .map_err(|error| {
                ServerError::new(ErrorCode::BadRequest, format!("the agent stopped: {error}"))
            })?;
        inner.pending.remove(position);
        if decision == AgentDecision::DenyAndStop {
            hold::hold(&mut inner, muxy_protocol::HeldReason::Stopped);
        }
        let mut records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                    id: approval.to_owned(),
                    decision: Some(decision),
                }),
            )
            .into_iter()
            .collect();
        records.extend(self.unblock(&mut inner));
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// Answers a question the agent waits for, or declines it with `None`.
    pub(crate) fn answer_question(
        &self,
        question: &str,
        answers: Option<Vec<QuestionAnswer>>,
    ) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        let gone = || ServerError::new(ErrorCode::BadRequest, "question no longer waiting");
        let position = inner
            .questions
            .iter()
            .position(|q| q.id == question)
            .ok_or_else(gone)?;
        // One answer per question; a client that sent fewer or more is wrong.
        if let Some(answers) = &answers
            && answers.len() != inner.questions[position].questions.len()
        {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "one answer for each question",
            ));
        }
        let answered = answers.is_some();
        let agent = inner.agent.as_ref().ok_or_else(gone)?;
        agent
            .answer_question(
                &QuestionId(question.to_owned()),
                answers.map(convert::answers),
            )
            .map_err(|error| {
                ServerError::new(ErrorCode::BadRequest, format!("the agent stopped: {error}"))
            })?;
        inner.questions.remove(position);
        let mut records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::QuestionResolved(QuestionResolvedEvent {
                    id: question.to_owned(),
                    answered,
                }),
            )
            .into_iter()
            .collect();
        records.extend(self.unblock(&mut inner));
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// The agent works on once nothing waits for the user. When only a
    /// background subagent asked, no turn runs, and what waited for the
    /// answer goes on.
    fn unblock(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        if !unblocked(inner) {
            return Vec::new();
        }
        self.report(inner, false);
        if inner.turn {
            return Vec::new();
        }
        self.go_on(inner)
    }

    /// Between turns: applies settings that waited, then sends the next
    /// queued prompt.
    fn go_on(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let mut records = self.apply_settings(inner);
        if let Some(thread) = self.me.upgrade() {
            records.extend(thread.run_queue(inner));
        }
        records
    }

    /// Stops the agent for settings that changed, once it neither works nor
    /// runs anything in the background; the next prompt starts it with them.
    /// Until then it takes them as it runs, as far as it can.
    fn apply_settings(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        // A background subagent that waits for an approval is no reason to
        // wait: the running agent takes them.
        let asks = inner.state == AgentState::Blocked
            && !inner.turn
            && inner.unstarted == 0
            && inner.background.count > 0;
        if !inner.restart || (busy(inner) && !asks) {
            return Vec::new();
        }
        let wait = inner
            .news
            .and_then(|news| WAKE.checked_sub(news.elapsed()))
            .filter(|wait| !wait.is_zero());
        if inner.agent.is_none() || (inner.background.count == 0 && wait.is_none()) {
            retire_agent(inner);
            return Vec::new();
        }
        if inner.background.count == 0
            && let Some(wait) = wait
            && !inner.waiting
        {
            let (me, generation) = (self.me.clone(), inner.generation);
            inner.waiting = std::thread::Builder::new()
                .name(format!("thread-wait-{:x}", self.id.get()))
                .spawn(move || {
                    std::thread::sleep(wait);
                    if let Some(thread) = me.upgrade() {
                        thread.waited(generation);
                    }
                })
                .is_ok();
        }
        if inner.applied {
            return Vec::new();
        }
        inner.applied = true;
        let all = self.spec(&inner.meta).is_ok_and(|spec| {
            inner
                .agent
                .as_ref()
                .is_some_and(|agent| agent.configure(&spec).unwrap_or(false))
        });
        if all || inner.background.count == 0 {
            return Vec::new();
        }
        self.append(
            inner,
            ThreadEvent::Warning(TextEvent {
                text: "Full access starts once the agent's background work ends; until then it asks before running commands"
                    .to_owned(),
            }),
        )
        .into_iter()
        .collect()
    }

    /// The agent had its time to start a turn of its own ([`WAKE`]).
    fn waited(&self, generation: u64) {
        let mut inner = self.lock();
        inner.waiting = false;
        if inner.generation != generation || inner.discarded || inner.unloaded {
            return;
        }
        let records = self.go_on(&mut inner);
        self.publish(&mut inner, &records);
    }

    /// Keeps what the agent runs in the background now.
    fn background_changed(&self, inner: &mut Inner, background: BackgroundEvent) {
        if background.count < inner.background.count {
            inner.news = Some(Instant::now());
        }
        inner.background = background;
        inner.quiet = Instant::now();
        if inner.meta.background != inner.background.count {
            inner.meta.background = inner.background.count;
            self.save(inner);
        }
    }

    /// What ran in the background was the agent's, and its process ended:
    /// tells the user, as the agent won't. `clean` is whether the agent ended
    /// the tasks itself; one that was killed or crashed didn't.
    fn background_stopped(&self, inner: &mut Inner, clean: bool) -> Vec<ThreadRecord> {
        let count = inner.background.count;
        if count == 0 {
            return Vec::new();
        }
        self.background_changed(inner, BackgroundEvent::default());
        inner.news = None;
        let mut records: Vec<ThreadRecord> = self
            .append(inner, ThreadEvent::Background(BackgroundEvent::default()))
            .into_iter()
            .collect();
        records.extend(self.append(
            inner,
            ThreadEvent::Warning(TextEvent {
                text: match (count, clean) {
                    (1, true) => "1 background task ended with the agent".to_owned(),
                    (_, true) => format!("{count} background tasks ended with the agent"),
                    (1, false) => {
                        "The agent ended without stopping its background task, which may still be running"
                            .to_owned()
                    }
                    (_, false) => format!(
                        "The agent ended without stopping its {count} background tasks, which may still be running"
                    ),
                },
            }),
        ));
        records
    }

    /// Opens a channel of the thread for a client: the reply holds the
    /// latest records (or those after `after`) and later ones follow on the
    /// channel, with no gap and no overlap.
    pub(crate) fn open(
        &self,
        outbox: &Arc<Outbox>,
        channel: ChannelId,
        request: RequestId,
        recent: u16,
        after: Option<u64>,
    ) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        inner.log.sync().map_err(|error| super::storage(&error))?;
        let (records, more_before, restart, rest) = match after {
            None => {
                let page = inner
                    .log
                    .latest(usize::from(recent))
                    .map_err(|error| super::storage(&error))?;
                let (records, cut) = keep_newest(page.records);
                (records, page.more_before || cut, None, Vec::new())
            }
            Some(seq) => {
                if let Some(caught_up) = catch_up(&inner.log, seq)? {
                    caught_up
                } else {
                    // Too far behind to send everything it missed: start over.
                    let page = inner
                        .log
                        .latest(usize::from(recent))
                        .map_err(|error| super::storage(&error))?;
                    let (records, cut) = keep_newest(page.records);
                    (records, page.more_before || cut, Some(1), Vec::new())
                }
            }
        };
        let mut opened = info(&inner);
        opened.family = self.family(&inner);
        let reply = Message::Reply {
            id: request,
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: opened,
                records,
                more_before,
                restart,
            }))),
        };
        if !outbox.open_thread(channel, self.id, reply) {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "connection is closed",
            ));
        }
        if !rest.is_empty() {
            outbox.push_thread(channel, rest);
        }
        inner.subscribers.push(Subscriber {
            outbox: Arc::downgrade(outbox),
            channel,
        });
        Ok(())
    }

    pub(crate) fn history(&self, before: u64, max: u16) -> Result<ThreadPage, ServerError> {
        let mut inner = self.lock();
        inner.log.sync().map_err(|error| super::storage(&error))?;
        let page = inner
            .log
            .before(before, usize::from(max))
            .map_err(|error| super::storage(&error))?;
        let (records, cut) = keep_newest(page.records);
        Ok(ThreadPage {
            records,
            more_before: page.more_before || cut,
        })
    }

    /// Stops the agent for good and closes the clients' channels; the
    /// records are deleted by the caller.
    pub(super) fn discard(&self) {
        let mut inner = self.lock();
        inner.discarded = true;
        inner.generation += 1;
        if let Some(agent) = inner.agent.take() {
            agent.stop();
        }
        for subscriber in inner.subscribers.drain(..) {
            if let Some(outbox) = subscriber.outbox.upgrade() {
                outbox.close_thread(subscriber.channel, String::new());
            }
        }
    }

    /// The terminal the conversation was handed to.
    pub(crate) fn handed_to(&self) -> Option<SessionId> {
        self.peek().meta.terminal
    }

    /// What a terminal needs to continue the thread, or why it can't.
    pub(crate) fn handing(&self) -> Result<Handing, ServerError> {
        let inner = self.lock();
        can_hand_off(&inner, self.id)
    }

    /// Hands the conversation to `terminal`: ends the open turn, takes no
    /// more prompts, and tells the clients. Returns the agent, which the
    /// caller stops and waits for off the thread's lock, so the terminal's
    /// agent never writes to the session at the same time.
    pub(crate) fn hand_off(
        &self,
        terminal: SessionId,
    ) -> Result<Option<Arc<AgentRun>>, ServerError> {
        let inner = self.lock();
        can_hand_off(&inner, self.id)?;
        let (mut inner, stopped) = self.end_background(inner)?;
        let taken = can_hand_off(&inner, self.id).and_then(|_| {
            inner.meta.terminal = Some(terminal);
            save_meta(&inner.folder, &inner.meta).map_err(|error| {
                inner.meta.terminal = None;
                super::storage(&error)
            })
        });
        if let Err(error) = taken {
            if let Some(clean) = stopped {
                self.after_background(&mut inner, clean);
            }
            return Err(error);
        }
        let clean = stopped.unwrap_or(true);
        self.context.index.update(&inner.meta);
        // What happens in the terminal is not in the thread's turns.
        if !inner.turns.marks.is_empty() {
            inner.turns.gap = true;
            self.save_turns(&inner);
        }
        inner.restart = false;
        inner.unstarted = 0;
        inner.generation += 1;
        let agent = inner.agent.take();
        let mut records = self.withdraw_waiting(&mut inner);
        inner.state = AgentState::Idle;
        self.report(&inner, false);
        records.extend(self.end_open_turn(&mut inner, false));
        records.extend(self.background_stopped(&mut inner, clean));
        records.extend(self.append(
            &mut inner,
            ThreadEvent::HandedOff(HandedOffEvent {
                terminal: Some(terminal),
            }),
        ));
        self.publish(&mut inner, &records);
        Ok(agent)
    }

    /// Takes the conversation back from its terminal: the next prompt
    /// resumes the agent's session, with what happened in the terminal.
    /// Returns the terminal it had, if any.
    pub(crate) fn take_back(&self) -> Result<Option<SessionId>, ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        let Some(terminal) = inner.meta.terminal.take() else {
            return Ok(None);
        };
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            inner.meta.terminal = Some(terminal);
            return Err(super::storage(&error));
        }
        self.context.index.update(&inner.meta);
        let records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::HandedOff(HandedOffEvent { terminal: None }),
            )
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
        Ok(Some(terminal))
    }

    /// Links the thread to something else, or removes its link, and tells
    /// the clients. Setting the link it has records nothing.
    pub(crate) fn set_link(&self, link: Option<ThreadLink>) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.link == link {
            return Ok(());
        }
        let previous = std::mem::replace(&mut inner.meta.link, link.clone());
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            inner.meta.link = previous;
            return Err(super::storage(&error));
        }
        let records: Vec<_> = self
            .append(&mut inner, ThreadEvent::Linked(LinkedEvent { link }))
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// Renames the thread as the user: the title is kept from then on
    /// whatever the agent reports. Tells the clients like an agent's title
    /// does; the title it has already records nothing.
    pub(crate) fn set_title(&self, title: &str) -> Result<(), ServerError> {
        let title = title.trim();
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.title_set_by_user && inner.meta.title == title {
            return Ok(());
        }
        let previous = (
            std::mem::take(&mut inner.meta.title),
            inner.meta.title_set_by_user,
        );
        title.clone_into(&mut inner.meta.title);
        inner.meta.title_set_by_user = true;
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            (inner.meta.title, inner.meta.title_set_by_user) = previous;
            return Err(super::storage(&error));
        }
        if let Err(error) = self.context.catalog.set_thread_title(self.id, title) {
            log::error!("thread {:x} title: {error}", self.id.get());
        }
        let records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::Title(TextEvent {
                    text: title.to_owned(),
                }),
            )
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// Changes the model, effort, fast mode or access from the next turn on.
    /// An agent that runs is stopped, at once when idle or else once its
    /// turn and its background work end; the next prompt starts it again,
    /// continuing its session.
    pub(crate) fn configure(&self, settings: ThreadSettings) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        if inner.meta.settings() == settings {
            return Ok(());
        }
        let previous = inner.meta.settings();
        self.context
            .agents
            .check_settings(inner.meta.provider, Some(&previous), &settings)?;
        inner.meta.set_settings(settings.clone());
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            inner.meta.set_settings(previous);
            return Err(super::storage(&error));
        }
        self.context.index.update(&inner.meta);
        inner.restart = true;
        inner.applied = false;
        // Less access doesn't wait for the end of a turn.
        if (settings.plan && !previous.plan)
            || access_rank(settings.access) < access_rank(previous.access)
        {
            self.restrict_agent(&inner);
        }
        let mut records: Vec<_> = self
            .append(&mut inner, ThreadEvent::Configured(settings))
            .into_iter()
            .collect();
        records.extend(self.apply_settings(&mut inner));
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// Tells the running agent of an access lowered during its turn.
    fn restrict_agent(&self, inner: &Inner) {
        if let (Some(agent), Ok(spec)) = (&inner.agent, self.spec(&inner.meta))
            && let Err(error) = agent.restrict(&spec)
        {
            log::debug!("thread {:x}: access not lowered: {error}", self.id.get());
        }
    }

    /// The thread's folder.
    pub(crate) fn directory(&self) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(&self.peek().meta.info.directory.0))
    }

    #[cfg(test)]
    pub(crate) fn info(&self) -> ThreadInfo {
        info(&self.peek())
    }

    #[cfg(test)]
    pub(crate) fn has_agent(&self) -> bool {
        self.peek().agent.is_some()
    }

    /// Asks the agent to stop, and takes nothing more from it. Whoever calls
    /// it waits for the agent, off the thread's lock, and then calls
    /// [`Thread::agent_stopped`]: until then the thread takes no prompt.
    #[must_use]
    pub(super) fn stop_agent(&self) -> Option<Arc<AgentRun>> {
        begin_stop(&mut self.lock())
    }

    /// Records that the agent was stopped, and goes on with what waited for
    /// that; `clean` is whether it ended its background work.
    pub(super) fn agent_stopped(&self, clean: bool) {
        let mut inner = self.lock();
        inner.ending = None;
        if !inner.discarded {
            super::orphan::forget_ended(&inner.folder);
        }
        // With an agent again, someone else who waited went on already.
        if !inner.discarded && !inner.unloaded && inner.agent.is_none() {
            self.after_stop(&mut inner, clean);
        }
    }

    fn after_stop(&self, inner: &mut Inner, clean: bool) {
        inner.turn = false;
        let mut records = self.withdraw_waiting(inner);
        inner.state = AgentState::Idle;
        self.report(inner, false);
        records.extend(self.end_open_turn(inner, false));
        records.extend(self.background_stopped(inner, clean));
        if !records.is_empty() {
            self.save(inner);
        }
        if !self.context.agents.stopping() {
            records.extend(self.go_on(inner));
        }
        self.publish(inner, &records);
    }

    /// Ends an agent that runs something in the background, with that work,
    /// and waits for it without the thread's lock; the thread takes no prompt
    /// meanwhile. `None` when there is nothing to end, else whether the agent
    /// ended its work itself. The caller goes on without an agent, and calls
    /// [`Thread::after_background`] last.
    #[allow(clippy::type_complexity, reason = "the lock, and what was stopped")]
    fn end_background<'a>(
        &'a self,
        mut inner: MutexGuard<'a, Inner>,
    ) -> Result<(MutexGuard<'a, Inner>, Option<bool>), ServerError> {
        if inner.background.count == 0 || inner.agent.is_none() {
            return Ok((inner, None));
        }
        let Some(agent) = begin_stop(&mut inner) else {
            return Ok((inner, None));
        };
        drop(inner);
        let ended = agent.stop_and_wait(STOP_WAIT);
        let clean = ended && agent.stopped_cleanly();
        let mut inner = self.lock();
        inner.ending = None;
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        // The thread was cancelled, or the server stops, meanwhile: whoever
        // did it went on already.
        if inner.agent.is_some() || self.context.agents.stopping() {
            return Err(stopping());
        }
        if !ended {
            self.after_background(&mut inner, false);
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "The agent and its background work did not stop",
            ));
        }
        Ok((inner, Some(clean)))
    }

    /// After [`Thread::end_background`]: records what its caller didn't, when
    /// it failed, and sends a prompt that came meanwhile.
    fn after_background(&self, inner: &mut Inner, clean: bool) {
        if inner.background.count > 0 {
            self.after_stop(inner, clean);
            return;
        }
        let records = self.go_on(inner);
        self.publish(inner, &records);
    }

    /// Whether nothing of an earlier agent is still being stopped.
    pub(super) fn is_ready(&self) -> bool {
        self.peek().ending.is_none()
    }

    /// Ends the agent a killed server left running; prompts wait for that.
    fn end_orphan(&self, inner: &mut Inner, orphan: super::orphan::Orphan) {
        log::warn!(
            "thread {:x}: its agent outlived the server that started it; stopping it",
            self.id.get()
        );
        inner.ending = Some(Ending::Orphan);
        let me = self.me.clone();
        let waits = std::thread::Builder::new()
            .name(format!("thread-orphan-{:x}", self.id.get()))
            .spawn(move || {
                let clean = orphan.end();
                if let Some(thread) = me.upgrade() {
                    thread.agent_stopped(clean);
                }
            });
        if let Err(error) = waits {
            log::error!("thread {:x}: {error}", self.id.get());
            inner.ending = None;
        }
    }

    /// Ends a turn the agent can no longer finish, after the server stopped
    /// it or died: its approvals are withdrawn and the turn is interrupted.
    /// A turn found open at load (`after_restart`) ended when the log did, not
    /// now, so the downtime does not count as its duration.
    fn end_open_turn(&self, inner: &mut Inner, after_restart: bool) -> Vec<ThreadRecord> {
        let open = records_since_last_turn(&inner.log);
        let turn = open.iter().any(|record| {
            matches!(
                record.event,
                ThreadEvent::Prompt(_) | ThreadEvent::TurnStarted(_)
            )
        });
        if !turn {
            return Vec::new();
        }
        let at = after_restart
            .then(|| open.last().map(|record| record.time))
            .flatten();
        let mut unanswered: Vec<String> = Vec::new();
        let mut unasked: Vec<String> = Vec::new();
        for record in &open {
            match &record.event {
                ThreadEvent::ApprovalRequested(approval) => unanswered.push(approval.id.clone()),
                ThreadEvent::ApprovalResolved(resolved) => {
                    unanswered.retain(|id| *id != resolved.id);
                }
                ThreadEvent::QuestionRequested(request) => unasked.push(request.id.clone()),
                ThreadEvent::QuestionResolved(resolved) => {
                    unasked.retain(|id| *id != resolved.id);
                }
                _ => {}
            }
        }
        let mut records = Vec::new();
        for id in unanswered {
            records.extend(self.append_at(
                inner,
                at,
                ThreadEvent::ApprovalResolved(ApprovalResolvedEvent { id, decision: None }),
            ));
        }
        for id in unasked {
            records.extend(self.append_at(
                inner,
                at,
                ThreadEvent::QuestionResolved(QuestionResolvedEvent {
                    id,
                    answered: false,
                }),
            ));
        }
        records.extend(self.append_at(
            inner,
            at,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Interrupted,
            }),
        ));
        records
    }

    /// Withdraws the approvals a background subagent waited for when the
    /// server stopped: they may be older than the end of the last turn.
    fn withdraw_lost_approvals(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let Ok(page) = inner.log.before(u64::MAX, MAX_THREAD_RECORDS) else {
            return Vec::new();
        };
        let mut waiting: Vec<String> = Vec::new();
        for record in &page.records {
            match &record.event {
                ThreadEvent::ApprovalRequested(approval) => waiting.push(approval.id.clone()),
                ThreadEvent::ApprovalResolved(resolved) => waiting.retain(|id| *id != resolved.id),
                _ => {}
            }
        }
        waiting
            .into_iter()
            .filter_map(|id| {
                self.append(
                    inner,
                    ThreadEvent::ApprovalResolved(ApprovalResolvedEvent { id, decision: None }),
                )
            })
            .collect()
    }

    /// Withdraws the approvals and questions still waiting, when the turn or
    /// the agent ended.
    fn withdraw_waiting(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let mut records = Vec::new();
        for question in std::mem::take(&mut inner.questions) {
            records.extend(self.append(
                inner,
                ThreadEvent::QuestionResolved(QuestionResolvedEvent {
                    id: question.id,
                    answered: false,
                }),
            ));
        }
        for approval in std::mem::take(&mut inner.pending) {
            records.extend(self.append(
                inner,
                ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                    id: approval.id,
                    decision: None,
                }),
            ));
        }
        records
    }

    /// Records a question the agent asked or withdrew, or hands any other
    /// event back.
    fn record_question(
        &self,
        inner: &mut Inner,
        event: atur_agent::ThreadEvent,
    ) -> Result<Vec<ThreadRecord>, atur_agent::ThreadEvent> {
        match event {
            atur_agent::ThreadEvent::QuestionResolved(id) => {
                // The agent withdrew it, or its turn ended.
                let mut records = Vec::new();
                if let Some(position) = inner.questions.iter().position(|q| q.id == id.0) {
                    inner.questions.remove(position);
                    records.extend(self.append(
                        inner,
                        ThreadEvent::QuestionResolved(QuestionResolvedEvent {
                            id: id.0,
                            answered: false,
                        }),
                    ));
                    records.extend(self.unblock(inner));
                }
                Ok(records)
            }
            atur_agent::ThreadEvent::QuestionRequested(prompt) => {
                let id = QuestionId(prompt.id.0.clone());
                let request = convert::question(prompt)
                    .filter(|_| inner.questions.len() < MAX_THREAD_RECORDS);
                let Some(request) = request else {
                    // Nothing to show: declining lets the agent go on.
                    if let Some(agent) = &inner.agent {
                        let _ = agent.answer_question(&id, None);
                    }
                    let warning = ThreadEvent::Warning(TextEvent {
                        text: "The agent asked a question Atur can't show.".to_owned(),
                    });
                    return Ok(self.append(inner, warning).into_iter().collect());
                };
                inner.questions.push(request.clone());
                inner.state = AgentState::Blocked;
                let asked = ThreadEvent::QuestionRequested(request);
                Ok(self.append(inner, asked).into_iter().collect())
            }
            other => Err(other),
        }
    }

    /// Records what the agent reported.
    fn record(&self, events: Vec<atur_agent::ThreadEvent>, generation: u64) {
        let events = self.store_images(events, generation);
        let mut inner = self.lock();
        if inner.generation != generation || inner.discarded || inner.unloaded {
            return;
        }
        let mut records = Vec::new();
        let mut completed = false;
        let before = inner.state;
        for event in events {
            let event = match event {
                Arrived::Stored(event) => {
                    records.extend(self.append(&mut inner, event));
                    continue;
                }
                Arrived::Agent(event) => event,
            };
            match &event {
                atur_agent::ThreadEvent::ApprovalResolved(id) => {
                    records.extend(self.approval_withdrawn(&mut inner, &id.0));
                    unblocked(&mut inner);
                    continue;
                }
                // Becomes the turn's end when the turn finishes.
                atur_agent::ThreadEvent::Checkpoint { token } => {
                    if muxy_protocol::is_agent_argument(token) {
                        inner.turns.pending_end = Some(token.clone());
                    }
                    continue;
                }
                atur_agent::ThreadEvent::Unprompted => {
                    inner.unprompted_next = true;
                    continue;
                }
                _ => {}
            }
            let event = match self.record_question(&mut inner, event) {
                Ok(question) => {
                    records.extend(question);
                    continue;
                }
                Err(event) => event,
            };
            let Some(event) = convert::event(event) else {
                continue;
            };
            // Recorded only when they changed: every start of the agent
            // reports them.
            if let ThreadEvent::Commands(commands) = &event {
                if commands.commands == inner.commands {
                    continue;
                }
                inner.commands.clone_from(&commands.commands);
            }
            match &event {
                ThreadEvent::Ready(ready) => {
                    inner.meta.agent_session = Some(ready.agent_session.clone());
                    self.save(&inner);
                }
                // A title the user chose stays.
                ThreadEvent::Title(_) if inner.meta.title_set_by_user => continue,
                ThreadEvent::Title(title) => self.agent_titled(&mut inner, &title.text),
                ThreadEvent::Background(background) => {
                    if *background == inner.background {
                        continue;
                    }
                    self.background_changed(&mut inner, background.clone());
                }
                ThreadEvent::ApprovalRequested(approval) => {
                    if inner.pending.len() < MAX_THREAD_RECORDS {
                        inner.pending.push(approval.clone());
                    }
                    inner.state = AgentState::Blocked;
                }
                ThreadEvent::TurnStarted(_) => self.turn_starts(&mut inner),
                ThreadEvent::TurnFinished(_) => {
                    records.extend(self.turn_finishes(&mut inner));
                    completed = true;
                }
                ThreadEvent::Exited(_) => {
                    inner.turn = false;
                    records.extend(self.withdraw_waiting(&mut inner));
                    let clean = inner
                        .agent
                        .as_ref()
                        .is_some_and(|agent| agent.stopped_cleanly());
                    records.extend(self.background_stopped(&mut inner, clean));
                    inner.state = AgentState::Idle;
                    // The next prompt starts the agent again.
                    inner.agent = None;
                    inner.unstarted = 0;
                }
                _ => {}
            }
            records.extend(self.append_in_turn(&mut inner, event));
        }
        if completed || inner.state != before {
            self.report(&inner, completed);
        }
        records.extend(self.go_on(&mut inner));
        if inner.state != before && inner.state != AgentState::Working {
            // Keeps the turn's time across a restart.
            self.save(&inner);
        }
        self.publish(&mut inner, &records);
    }

    fn agent_titled(&self, inner: &mut Inner, title: &str) {
        title.clone_into(&mut inner.meta.title);
        self.save(inner);
        if let Err(error) = self.context.catalog.set_thread_title(self.id, title) {
            log::error!("thread {:x} title: {error}", self.id.get());
        }
    }

    fn turn_starts(&self, inner: &mut Inner) {
        inner.state = AgentState::Working;
        inner.turn = true;
        inner.unprompted = std::mem::take(&mut inner.unprompted_next);
        if inner.unprompted {
            children::goes_on(inner);
        } else {
            inner.unstarted = inner.unstarted.saturating_sub(1);
        }
        self.cut_applied(inner);
    }

    fn turn_finishes(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        inner.turn = false;
        inner.quiet = Instant::now();
        // The adapter withdrew the turn's own; what is left is asked by a
        // background subagent.
        let withdrawn = if inner.background.count == 0 {
            self.withdraw_waiting(inner)
        } else {
            Vec::new()
        };
        inner.state = if inner.pending.is_empty() {
            AgentState::Done
        } else {
            AgentState::Blocked
        };
        inner.news = inner.news.map(|_| Instant::now());
        withdrawn
    }

    /// The agent's session carries a rewind's or fork's cut from the first
    /// turn on, so it is not given again.
    fn cut_applied(&self, inner: &mut Inner) {
        if inner.meta.cut.take().is_some() {
            self.save(inner);
        }
    }

    /// Appends the event; the end of a turn also records what can be done
    /// with it ([`Thread::turn_ended`]).
    fn append_in_turn(&self, inner: &mut Inner, event: ThreadEvent) -> Vec<ThreadRecord> {
        let finished = matches!(event, ThreadEvent::TurnFinished(_));
        let mut records: Vec<ThreadRecord> = self.append(inner, event).into_iter().collect();
        if finished {
            records.extend(self.turn_ended(inner));
        }
        records
    }

    /// The agent withdrew an approval, or its turn ended: records that it
    /// was not answered.
    fn approval_withdrawn(&self, inner: &mut Inner, id: &str) -> Option<ThreadRecord> {
        let position = inner
            .pending
            .iter()
            .position(|approval| approval.id == id)?;
        inner.pending.remove(position);
        self.append(
            inner,
            ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                id: id.to_owned(),
                decision: None,
            }),
        )
    }

    /// Stores the images among the agent's events, before the thread's lock
    /// is taken: encoding one takes a while.
    /// Events of a stopped run or a thread that stopped recording are
    /// dropped later anyway; their images are not stored.
    fn store_images(&self, events: Vec<atur_agent::ThreadEvent>, generation: u64) -> Vec<Arrived> {
        let mut folder: Option<Option<PathBuf>> = None;
        events
            .into_iter()
            .filter_map(|event| match event {
                atur_agent::ThreadEvent::Image { item, image } => {
                    let folder = folder.get_or_insert_with(|| {
                        let inner = self.peek();
                        (inner.generation == generation && !inner.discarded && !inner.unloaded)
                            .then(|| inner.folder.clone())
                    });
                    let folder = folder.as_ref()?;
                    Some(Arrived::Stored(
                        self.context.images.event(folder, item, image),
                    ))
                }
                event => Some(Arrived::Agent(event)),
            })
            .collect()
    }

    /// Makes new records durable, starts a seal that is due and sends the
    /// records to the clients. Synced first, so a power cut never takes back
    /// a record number a client has seen.
    fn publish(&self, inner: &mut Inner, records: &[ThreadRecord]) {
        if !records.is_empty() {
            self.context.index.touch(self.id, inner.meta.updated);
        }
        if !sync(inner, self.id) {
            // Clients reopen and catch up once the records are on disk.
            for subscriber in inner.subscribers.drain(..) {
                if let Some(outbox) = subscriber.outbox.upgrade() {
                    outbox.close_thread(subscriber.channel, UNSAVED.to_owned());
                }
            }
        }
        self.seal_if_due(inner);
        fan_out(inner, records);
        self.follow_task(inner);
    }

    /// Starts a seal that is due, such as one to retry after it failed.
    pub(super) fn seal_now_if_due(&self) {
        let mut inner = self.peek();
        if !inner.discarded && !inner.unloaded {
            self.seal_if_due(&mut inner);
        }
    }

    /// Hands a due seal to the background worker, or seals here when the
    /// worker has stopped.
    fn seal_if_due(&self, inner: &mut Inner) {
        if !inner.log.wants_seal() {
            return;
        }
        let Some(job) = inner.log.take_seal() else {
            return;
        };
        if let Err(std::sync::mpsc::SendError(Work::Seal(_, job))) =
            self.context.work.send(Work::Seal(self.me.clone(), job))
        {
            let sealed = job.compress();
            self.finished_seal(inner, sealed);
        }
    }

    /// Saves a seal the background worker compressed.
    pub(super) fn finish_seal(&self, sealed: io::Result<Sealed>) {
        let mut inner = self.peek();
        if inner.discarded || inner.unloaded {
            return;
        }
        self.finished_seal(&mut inner, sealed);
        // The live log may have filled up again meanwhile.
        self.seal_if_due(&mut inner);
    }

    fn finished_seal(&self, inner: &mut Inner, sealed: io::Result<Sealed>) {
        if let Err(error) = inner.log.finish_seal(sealed) {
            log::error!("thread {:x}: sealing failed: {error}", self.id.get());
        }
    }

    /// Takes the thread out of use when nothing used it for [`IDLE`]: no
    /// agent, no client watching, no seal in progress. The caller holds the
    /// only other reference, so no request can reach this copy afterwards.
    pub(super) fn unload_if_idle(&self) -> bool {
        let mut inner = self.peek();
        inner.subscribers.retain(|subscriber| {
            subscriber
                .outbox
                .upgrade()
                .is_some_and(|outbox| outbox.has_thread(subscriber.channel))
        });
        // Every record was synced when it was published; one that failed
        // keeps the thread until a later sync succeeds.
        let idle = inner.agent.is_none()
            && inner.ending.is_none()
            && inner.subscribers.is_empty()
            && !inner.log.is_sealing()
            && inner.log.is_synced()
            && inner.last_used.elapsed() >= IDLE;
        if idle {
            inner.unloaded = true;
        }
        idle
    }

    #[cfg(test)]
    pub(super) fn age(&self, by: Duration) {
        let mut inner = self.peek();
        inner.last_used = inner.last_used.checked_sub(by).unwrap_or(inner.last_used);
    }

    fn agent_ended(&self, generation: u64) {
        let mut inner = self.lock();
        if !inner.discarded {
            super::orphan::forget_ended(&inner.folder);
        }
        if inner.generation == generation {
            inner.agent = None;
            inner.unstarted = 0;
            inner.restart = false;
        }
    }

    /// Records the earlier turns of the conversation a new thread continues,
    /// at the times they happened, before its agent starts.
    pub(super) fn record_history(&self, history: Vec<(u64, ThreadEvent)>) -> io::Result<()> {
        let mut inner = self.lock();
        let recorded = !history.is_empty();
        for (time, event) in history {
            inner.log.push(time, event)?;
            inner.meta.updated = inner.meta.updated.max(time);
        }
        if recorded {
            self.save(&inner);
        }
        Ok(())
    }

    fn append(&self, inner: &mut Inner, event: ThreadEvent) -> Option<ThreadRecord> {
        self.append_at(inner, None, event)
    }

    /// Appends a record stamped `time` (Unix milliseconds), or now.
    fn append_at(
        &self,
        inner: &mut Inner,
        time: Option<u64>,
        event: ThreadEvent,
    ) -> Option<ThreadRecord> {
        let time = time.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                })
        });
        match inner.log.push(time, event) {
            Ok(record) => {
                inner.meta.updated = inner.meta.updated.max(time);
                Some(record)
            }
            Err(error) => {
                log::error!(
                    "thread {:x}: could not save a record: {error}",
                    self.id.get()
                );
                None
            }
        }
    }

    fn save(&self, inner: &Inner) {
        match save_meta(&inner.folder, &inner.meta) {
            Ok(()) => self.context.index.update(&inner.meta),
            Err(error) => log::error!("thread {:x}: {error}", self.id.get()),
        }
    }

    fn report(&self, inner: &Inner, completed: bool) {
        self.context.activity.update(
            AgentActivity {
                session: self.id,
                project: inner.meta.info.project,
                provider: inner.meta.provider,
                state: inner.state,
            },
            completed,
        );
    }
}

/// The server's own index file for the copies of the folder, in the thread's
/// folder.
const INDEX: &str = "snapshot.index";
/// The temporary index of a restore.
const RESTORE_INDEX: &str = "restore.index";

/// What a fork takes from its original thread.
#[derive(Debug)]
pub(crate) struct Fork {
    /// The agent's name for the end of the turn it continues from.
    pub(crate) token: String,
    /// The turns it keeps.
    pub(crate) marks: Vec<Mark>,
    /// The original's records up to there: record number, time, event.
    pub(crate) records: Vec<(u64, u64, ThreadEvent)>,
}

/// An original thread's details and what its fork takes.
#[derive(Debug)]
pub(crate) struct ForkSeed {
    pub(crate) meta: Meta,
    pub(crate) fork: Fork,
}

/// The records a fork keeps: what the conversation said and did, not how the
/// original's agent and clients happened to be connected.
fn continues_in_a_fork(event: &ThreadEvent) -> bool {
    !matches!(
        event,
        ThreadEvent::Ready(_)
            | ThreadEvent::Exited(_)
            | ThreadEvent::HandedOff(_)
            | ThreadEvent::Queue(_)
            | ThreadEvent::Configured(_)
            | ThreadEvent::Commands(_)
            | ThreadEvent::Background(_)
            | ThreadEvent::ApprovalRequested(_)
            | ThreadEvent::ApprovalResolved(_)
            | ThreadEvent::QuestionRequested(_)
            | ThreadEvent::QuestionResolved(_)
            | ThreadEvent::Linked(_)
            | ThreadEvent::Title(_)
            | ThreadEvent::Warning(_)
            | ThreadEvent::Checkpoint(_)
            | ThreadEvent::Rewound(_)
            | ThreadEvent::Delegated(_)
            | ThreadEvent::Unrecognized(_)
    )
}

/// Every record of the log, oldest first.
fn read_all(log: &ThreadLog) -> io::Result<Vec<ThreadRecord>> {
    let mut all = Vec::new();
    let mut from = 0;
    loop {
        let (page, more) = log.since(from, MAX_THREAD_RECORDS)?;
        let Some(last) = page.last().map(|record| record.seq) else {
            break;
        };
        from = last;
        all.extend(page);
        if !more {
            break;
        }
    }
    Ok(all)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// What a turn starts with.
struct Beginning {
    before: Before,
    snapshot: Option<String>,
    number: u64,
}

fn directory_of(meta: &Meta) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&meta.info.directory.0))
}

/// What an app may do with the prompt of `mark`.
fn checkpoint_of(mark: &Mark) -> CheckpointEvent {
    CheckpointEvent {
        prompt: mark.prompt,
        files: mark.snapshot.is_some(),
        rewind: mark.before != Before::Unknown,
        fork: mark.end.is_some(),
    }
}

/// A turn runs or a prompt waits for one, so the agent must not stop yet; or
/// it is being stopped, so nothing can begin.
fn busy(inner: &Inner) -> bool {
    inner.ending.is_some()
        || inner.unstarted > 0
        || matches!(inner.state, AgentState::Working | AgentState::Blocked)
}

/// Ends the wait for the user when nothing waits any more; whether it did.
fn unblocked(inner: &mut Inner) -> bool {
    let ends = inner.pending.is_empty()
        && inner.questions.is_empty()
        && inner.state == AgentState::Blocked;
    if ends {
        inner.state = if inner.turn {
            AgentState::Working
        } else {
            AgentState::Done
        };
    }
    ends
}

/// Whether the thread's agent may change files now: in a turn, or through a
/// subagent in the background.
fn changes_files(inner: &Inner) -> bool {
    busy(inner)
        || inner
            .background
            .tasks
            .iter()
            .any(|task| task.kind == muxy_protocol::ToolKind::Subagent)
}

/// How much an access allows, to tell a lower one.
fn access_rank(access: muxy_protocol::AgentAccess) -> u8 {
    match access {
        muxy_protocol::AgentAccess::Ask => 0,
        muxy_protocol::AgentAccess::AcceptEdits => 1,
        _ => 2,
    }
}

/// Takes the agent from the thread and asks it to stop; the thread is busy
/// until [`Inner::ending`] is cleared. One that is being stopped already is
/// given again.
fn begin_stop(inner: &mut Inner) -> Option<Arc<AgentRun>> {
    if let Some(ending) = &inner.ending {
        return match ending {
            Ending::Agent(agent) => Some(Arc::clone(agent)),
            Ending::Orphan => None,
        };
    }
    inner.restart = false;
    inner.unstarted = 0;
    inner.generation += 1;
    let agent = inner.agent.take()?;
    agent.stop();
    inner.ending = Some(Ending::Agent(Arc::clone(&agent)));
    Some(agent)
}

/// Stops the running turn, if one runs.
fn interrupt_agent(inner: &Inner) -> Result<(), ServerError> {
    inner.agent.as_ref().map_or(Ok(()), |agent| {
        agent.interrupt().map_err(|error| {
            ServerError::new(ErrorCode::BadRequest, format!("the agent stopped: {error}"))
        })
    })
}

/// Stops a thread's agent, ignoring its late events; the next prompt starts
/// it again with the thread's settings.
fn retire_agent(inner: &mut Inner) {
    inner.restart = false;
    inner.unstarted = 0;
    inner.generation += 1;
    if let Some(agent) = inner.agent.take() {
        agent.stop();
    }
}

fn info(inner: &Inner) -> ThreadInfo {
    ThreadInfo {
        provider: inner.meta.provider,
        title: inner.meta.title.clone(),
        state: inner.state,
        agent_session: inner.meta.agent_session.clone(),
        model: inner.meta.model.clone(),
        pending: inner.pending.clone(),
        terminal: inner.meta.terminal,
        link: inner.meta.link.clone(),
        origin: inner.meta.origin.clone(),
        pending_questions: inner.questions.clone(),
        settings: Some(inner.meta.settings()),
        queue: queue_event(inner),
        commands: inner.commands.clone(),
        background: inner.background.clone(),
        family: None,
        held: inner.meta.hold.shown,
    }
}

/// Refuses images a prompt can't carry: too many or too large together,
/// or not PNG, JPEG, GIF or WebP by their bytes.
pub(crate) fn check_prompt_images(
    images: &[muxy_protocol::PromptImage],
) -> Result<(), ServerError> {
    muxy_protocol::validate_prompt_images(images).map_err(|code| {
        ServerError::new(
            code,
            format!(
                "a message takes up to {} images of {} MB together",
                muxy_protocol::MAX_PROMPT_IMAGES,
                muxy_protocol::MAX_PROMPT_IMAGE_BYTES / (1024 * 1024)
            ),
        )
    })?;
    if images
        .iter()
        .any(|image| muxy_protocol::sniff_image_type(&image.data).is_none())
    {
        return Err(ServerError::new(
            ErrorCode::BadRequest,
            "only PNG, JPEG, GIF and WebP images can be sent",
        ));
    }
    Ok(())
}

/// The queue as apps see it.
fn queue_event(inner: &Inner) -> muxy_protocol::QueueEvent {
    muxy_protocol::QueueEvent {
        prompts: inner
            .queue
            .prompts
            .iter()
            .map(|queued| muxy_protocol::QueuedPrompt {
                id: queued.id,
                text: convert::cut_to(queued.prompt.text.clone(), muxy_protocol::MAX_EVENT_TEXT),
                images: queued.shown.clone(),
            })
            .collect(),
        paused: inner.queue.paused,
    }
}

/// The most image bytes a thread's queue holds, as it keeps them in memory.
const MAX_QUEUED_IMAGE_BYTES: usize = 48 * 1024 * 1024;
/// The most text a thread's queue holds, so its record fits a frame.
const MAX_QUEUED_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Refuses a prompt the queue has no room for.
fn queue_room(
    inner: &Inner,
    text: &str,
    images: &[atur_agent::PromptImage],
) -> Result<(), ServerError> {
    let prompts = &inner.queue.prompts;
    let images_held: usize = prompts
        .iter()
        .flat_map(|queued| &queued.prompt.images)
        .chain(images)
        .map(|image| image.data.len())
        .sum();
    let text_held: usize = prompts
        .iter()
        .map(|queued| queued.prompt.text.len())
        .sum::<usize>()
        + text.len();
    if prompts.len() >= muxy_protocol::MAX_QUEUED_PROMPTS
        || images_held > MAX_QUEUED_IMAGE_BYTES
        || text_held > MAX_QUEUED_TEXT_BYTES
    {
        return Err(ServerError::new(
            ErrorCode::BadRequest,
            "the queue is full: wait for the agent, or remove a queued message",
        ));
    }
    Ok(())
}

/// A thread's queue of prompts.
#[derive(Default)]
struct Queue {
    /// In the order they run.
    prompts: Vec<Queued>,
    /// The ID of the latest queued prompt.
    next: u64,
    /// The user stopped the turn: the queue waits until they send again.
    paused: bool,
}

/// A prompt waiting in a thread's queue.
struct Queued {
    id: u64,
    /// As the agent gets it.
    prompt: atur_agent::UserPrompt,
    /// Its images as recorded.
    shown: Vec<muxy_protocol::ImageEvent>,
    /// The thread it comes from, if not the user.
    from: Option<muxy_protocol::PromptFrom>,
}

fn can_hand_off(inner: &Inner, id: SessionId) -> Result<Handing, ServerError> {
    let meta = &inner.meta;
    if inner.discarded {
        return Err(ServerError::unknown_session(id));
    }
    if inner.ending.is_some() {
        return Err(stopping());
    }
    if meta.terminal.is_some() {
        return Err(ServerError::new(
            ErrorCode::BadRequest,
            "This conversation is already open in a terminal.",
        ));
    }
    if !super::handoff::resumes_in_terminal(meta.provider) {
        return Err(ServerError::new(
            ErrorCode::Unsupported,
            format!(
                "{} can't continue a conversation in a terminal.",
                meta.provider.name()
            ),
        ));
    }
    // `codex resume` can't start in plan mode, so the terminal would run
    // with the plan mode dropped. Refuse instead of silently lifting it.
    if meta.plan && meta.provider == muxy_protocol::AgentProvider::Codex {
        return Err(ServerError::new(
            ErrorCode::BadRequest,
            "Codex can't continue in plan mode in a terminal. Turn plan mode off first.",
        ));
    }
    let Some(agent_session) = meta.agent_session.clone() else {
        return Err(ServerError::new(
            ErrorCode::BadRequest,
            "The agent has no session to continue yet; send it a prompt first.",
        ));
    };
    Ok(Handing {
        info: meta.info.clone(),
        provider: meta.provider,
        agent_session,
        model: meta.model.clone(),
        access: meta.access,
        plan: meta.plan,
        home: meta.home.clone(),
    })
}

/// Told to clients whose channel closed because records couldn't be saved.
const UNSAVED: &str = "Atur couldn't save this thread's records; open it again.";

/// Whether the records are on disk.
fn sync(inner: &mut Inner, id: SessionId) -> bool {
    match inner.log.sync() {
        Ok(()) => true,
        Err(error) => {
            log::error!("thread {:x}: could not sync its records: {error}", id.get());
            false
        }
    }
}

fn fan_out(inner: &mut Inner, records: &[ThreadRecord]) {
    if records.is_empty() {
        return;
    }
    inner.subscribers.retain(|subscriber| {
        subscriber
            .outbox
            .upgrade()
            .is_some_and(|outbox| outbox.push_thread(subscriber.channel, records.to_vec()))
    });
}

/// Saves the thread's details durably: a thread whose records survive a
/// power cut must keep its `meta.json` too.
fn save_meta(folder: &std::path::Path, meta: &Meta) -> io::Result<()> {
    let temporary = folder.join("meta.json.tmp");
    let mut file = fs::File::create(&temporary)?;
    io::Write::write_all(&mut file, &serde_json::to_vec_pretty(meta)?)?;
    file.sync_all()?;
    fs::rename(temporary, folder.join("meta.json"))?;
    fs::File::open(folder)?.sync_all()
}

/// The records after the last end of a turn or of the agent, reading back
/// through sealed chunks: a long turn is sealed in parts before it ends.
fn records_since_last_turn(log: &ThreadLog) -> Vec<ThreadRecord> {
    /// Enough for any turn worth ending; older ones are left as they are.
    const PAGES: usize = 64;
    let mut newest_first = Vec::new();
    let mut before = u64::MAX;
    for _ in 0..PAGES {
        let Ok(page) = log.before(before, MAX_THREAD_RECORDS) else {
            break;
        };
        for record in page.records.into_iter().rev() {
            if matches!(
                record.event,
                ThreadEvent::TurnFinished(_) | ThreadEvent::Exited(_)
            ) {
                newest_first.reverse();
                return newest_first;
            }
            before = record.seq;
            newest_first.push(record);
        }
        if !page.more_before {
            break;
        }
    }
    newest_first.reverse();
    newest_first
}

/// The records a reconnecting client missed: those for the reply, whether
/// older ones exist, where it restarts, and those that follow on the
/// channel. `None` when it missed more than [`CATCH_UP_BYTES`].
#[allow(clippy::type_complexity, reason = "the parts of an Opened reply")]
fn catch_up(
    log: &ThreadLog,
    seq: u64,
) -> Result<Option<(Vec<ThreadRecord>, bool, Option<u64>, Vec<ThreadRecord>)>, ServerError> {
    let storage = |error: io::Error| super::storage(&error);
    let resume = log.after(seq, MAX_THREAD_RECORDS).map_err(storage)?;
    let mut bytes: usize = resume
        .records
        .iter()
        .map(|r| convert::weight(&r.event))
        .sum();
    let mut last = resume.records.last().map_or(seq, |r| r.seq);
    let mut more = resume.more_after;
    let mut rest = Vec::new();
    while more {
        let (next, more_after) = log.since(last, MAX_THREAD_RECORDS).map_err(storage)?;
        bytes += next
            .iter()
            .map(|r| convert::weight(&r.event))
            .sum::<usize>();
        if bytes > CATCH_UP_BYTES {
            return Ok(None);
        }
        more = more_after && !next.is_empty();
        last = next.last().map_or(last, |r| r.seq);
        rest.extend(next);
    }
    if bytes > CATCH_UP_BYTES {
        return Ok(None);
    }
    let (records, overflow) = keep_oldest(resume.records);
    let mut following = overflow;
    following.extend(rest);
    Ok(Some((
        records,
        resume.more_before,
        resume.restart,
        following,
    )))
}

/// The newest records that fit a reply, and whether older ones were left out.
fn keep_newest(mut records: Vec<ThreadRecord>) -> (Vec<ThreadRecord>, bool) {
    let mut bytes = 0;
    let keep = records
        .iter()
        .rev()
        .take_while(|record| {
            bytes += convert::weight(&record.event);
            bytes <= REPLY_BYTES
        })
        .count()
        .max(1)
        .min(records.len());
    let cut = keep < records.len();
    let dropped = records.len() - keep;
    records.drain(..dropped);
    (records, cut)
}

/// The oldest records that fit a reply, and the rest.
fn keep_oldest(mut records: Vec<ThreadRecord>) -> (Vec<ThreadRecord>, Vec<ThreadRecord>) {
    let mut bytes = 0;
    let keep = records
        .iter()
        .take_while(|record| {
            bytes += convert::weight(&record.event);
            bytes <= REPLY_BYTES
        })
        .count()
        .max(1)
        .min(records.len());
    let rest = records.split_off(keep);
    (records, rest)
}

/// Moves the agent's events into the thread, gathering streamed deltas for
/// a moment so a fast agent doesn't produce a record per token.
fn pump(thread: &Weak<Thread>, generation: u64, events: &Receiver<atur_agent::ThreadEvent>) {
    while let Ok(first) = events.recv() {
        let mut batch = vec![first];
        let deadline = Instant::now() + GATHER;
        while batch.len() < GATHER_EVENTS && batch.last().is_some_and(is_delta) {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => batch.push(event),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        let Some(thread) = thread.upgrade() else {
            return;
        };
        thread.record(merge_deltas(batch), generation);
    }
    if let Some(thread) = thread.upgrade() {
        thread.agent_ended(generation);
    }
}

fn is_delta(event: &atur_agent::ThreadEvent) -> bool {
    use atur_agent::ThreadEvent as E;
    matches!(
        event,
        E::TextDelta { .. } | E::ReasoningDelta { .. } | E::ToolOutput { .. }
    )
}

/// Joins neighbouring deltas of the same item.
fn merge_deltas(events: Vec<atur_agent::ThreadEvent>) -> Vec<atur_agent::ThreadEvent> {
    use atur_agent::ThreadEvent as E;
    let mut merged: Vec<E> = Vec::with_capacity(events.len());
    for event in events {
        match (merged.last_mut(), event) {
            (
                Some(E::TextDelta { item, delta }),
                E::TextDelta {
                    item: next,
                    delta: more,
                },
            )
            | (
                Some(E::ReasoningDelta { item, delta }),
                E::ReasoningDelta {
                    item: next,
                    delta: more,
                },
            )
            | (
                Some(E::ToolOutput { item, delta }),
                E::ToolOutput {
                    item: next,
                    delta: more,
                },
            ) if *item == next => delta.push_str(&more),
            (_, event) => merged.push(event),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use atur_agent::ThreadEvent as E;
    use muxy_protocol::TextEvent;

    #[test]
    fn neighbouring_deltas_of_one_item_are_joined() {
        let delta = |item: &str, text: &str| E::TextDelta {
            item: item.to_owned(),
            delta: text.to_owned(),
        };
        let merged = merge_deltas(vec![
            delta("a", "Hel"),
            delta("a", "lo"),
            delta("b", "x"),
            E::TurnStarted,
            delta("b", "y"),
            E::ToolOutput {
                item: "b".to_owned(),
                delta: "z".to_owned(),
            },
        ]);
        assert_eq!(
            merged,
            [
                delta("a", "Hello"),
                delta("b", "x"),
                E::TurnStarted,
                delta("b", "y"),
                E::ToolOutput {
                    item: "b".to_owned(),
                    delta: "z".to_owned()
                },
            ]
        );
    }

    #[test]
    fn the_open_turn_is_found_across_sealed_parts() {
        let folder = std::env::temp_dir().join(format!("atur-open-turn-{}", std::process::id()));
        let mut log = ThreadLog::open(&folder).unwrap();
        let output = |text: &str| {
            ThreadEvent::ToolOutput(muxy_protocol::ItemText {
                item: "t".to_owned(),
                text: text.to_owned(),
            })
        };
        log.append(
            0,
            ThreadEvent::Prompt(PromptEvent {
                text: "old".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
        )
        .unwrap();
        log.append(
            0,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        )
        .unwrap();
        log.append(
            0,
            ThreadEvent::Prompt(PromptEvent {
                text: "new".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
        )
        .unwrap();
        // Long enough that the turn is sealed before it ends.
        for _ in 0..=atur_thread_store::LIVE_RECORDS {
            log.append(0, output("x")).unwrap();
        }
        assert!(log.open_turn().len() < 10);
        let open = records_since_last_turn(&log);
        assert_eq!(
            open.first().map(|r| r.event.clone()),
            Some(ThreadEvent::Prompt(PromptEvent {
                text: "new".into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }))
        );
        let _ = ThreadLog::remove(&folder);
    }

    #[test]
    fn replies_keep_what_fits() {
        let record = |seq| ThreadRecord {
            seq,
            time: 0,
            event: ThreadEvent::Warning(TextEvent {
                text: "x".repeat(REPLY_BYTES / 3),
            }),
        };
        let records: Vec<_> = (1..=5).map(record).collect();
        let (newest, cut) = keep_newest(records.clone());
        assert!(cut);
        assert_eq!(newest.iter().map(|r| r.seq).collect::<Vec<_>>(), [4, 5]);
        let (oldest, rest) = keep_oldest(records);
        assert_eq!(oldest.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(rest.len(), 3);
    }
}
