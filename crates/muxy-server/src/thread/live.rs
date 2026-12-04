//! One thread: its records, its agent, and the clients watching it.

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
    ChannelId, CheckpointEvent, ErrorCode, FailedOutcome, HandedOffEvent, LinkedEvent,
    MAX_THREAD_RECORDS, Message, PromptEvent, QuestionAnswer, QuestionRequest,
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

/// The most record bytes in a reply; the rest follows on the channel or
/// stays in history. Frames hold 16 MiB.
const REPLY_BYTES: usize = 4 * 1024 * 1024;
/// The most a reconnecting client catches up on; further behind, it starts
/// over from the latest records.
const CATCH_UP_BYTES: usize = 8 * 1024 * 1024;
/// How long deltas are gathered into one record while the agent streams.
const GATHER: Duration = Duration::from_millis(40);
const GATHER_EVENTS: usize = 256;

/// A thread is unloaded once nothing used it for this long.
const IDLE: Duration = Duration::from_secs(10 * 60);

pub(super) struct Context {
    pub(super) activity: Arc<Activity>,
    pub(super) catalog: Arc<Catalog>,
    pub(super) agents: Arc<Agents>,
    pub(super) index: Arc<super::Index>,
    pub(super) images: Arc<super::images::Images>,
    pub(super) work: Sender<Work>,
    /// The server's threads in use, to see who else works in a folder.
    pub(super) loaded: Weak<super::Loaded>,
}

/// An agent event, or the record of one already handled.
enum Reported {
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

struct Subscriber {
    outbox: Weak<Outbox>,
    channel: ChannelId,
}

struct Inner {
    folder: PathBuf,
    log: ThreadLog,
    meta: Meta,
    agent: Option<AgentRun>,
    /// Counts agent runs, so a stopped run's late events are ignored.
    generation: u64,
    /// The settings changed during a turn: the agent restarts after it.
    restart: bool,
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
                generation: 0,
                restart: false,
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
        let meta = &inner.meta;
        let mut spec = self.context.agents.spec(
            meta.provider,
            PathBuf::from(OsStr::from_bytes(&meta.info.directory.0)),
            &meta.settings(),
            meta.agent_session.clone(),
            meta.home.clone(),
        )?;
        // After a rewind, or in a fork: the session goes on only up to the
        // end of a turn, until its first turn started.
        if let Some(cut) = &meta.cut {
            spec.resume_at = Some(cut.token.clone());
            spec.fork = cut.fork;
        }
        let (agent, events) = AgentRun::start(&spec).map_err(|error| {
            ServerError::new(
                ErrorCode::SpawnFailed,
                format!("could not start {}: {error}", meta.provider.name()),
            )
        })?;
        inner.generation += 1;
        inner.unstarted = 0;
        let generation = inner.generation;
        let thread = Arc::downgrade(self);
        std::thread::Builder::new()
            .name(format!("thread-{:x}", self.id.get()))
            .spawn(move || pump(&thread, generation, &events))
            .map_err(|error| ServerError::new(ErrorCode::SpawnFailed, error.to_string()))?;
        inner.agent = Some(agent);
        if self.context.catalog.session_status(self.id) != Some(SessionStatus::Live)
            && let Err(error) = self.context.catalog.restore_live(self.id)
        {
            log::error!("thread {:x} stays listed as ended: {error}", self.id.get());
        }
        self.report(inner, false);
        Ok(())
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
        let (records, sent) = if steer && busy(&inner) {
            self.steer_locked(&mut inner, prompt, shown)
        } else if steer {
            // No turn to steer: it runs now, past a queue the user stopped,
            // which stays stopped.
            self.start_prompt(&mut inner, prompt, shown)
        } else if busy(&inner) || !inner.queue.prompts.is_empty() {
            queue_room(&inner, text, &prompt.images)?;
            // Sending again resumes a queue the user stopped.
            inner.queue.paused = false;
            inner.queue.next += 1;
            let id = inner.queue.next;
            inner.queue.prompts.push(Queued { id, prompt, shown });
            let mut records: Vec<ThreadRecord> =
                self.queue_changed(&mut inner).into_iter().collect();
            records.extend(self.run_queue(&mut inner));
            (records, Ok(()))
        } else {
            inner.queue.paused = false;
            self.start_prompt(&mut inner, prompt, shown)
        };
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
    /// makes it a place to fork from.
    fn turn_ended(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let Some(token) = inner.turns.pending_end.take() else {
            return Vec::new();
        };
        let Some(mark) = inner.turns.marks.last_mut() else {
            return Vec::new();
        };
        mark.end = Some(token);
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
        let refuse = |message: &str| ServerError::new(ErrorCode::BadRequest, message);
        // Before this thread's lock is taken: the other threads' locks are
        // taken one at a time, never while holding another's.
        if restore_files {
            self.refuse_while_another_works_in_the_folder()?;
        }
        let mut inner = self.lock();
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
        if busy(&inner) {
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
        // Files first: nothing else changes when they can't be restored.
        let (saved, not_restored) = if restore_files {
            self.restore_files_before(&inner, &mark)?
        } else {
            (None, Vec::new())
        };
        let previous = (inner.meta.agent_session.clone(), inner.meta.cut.clone());
        match mark.before {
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
        inner.turns.rewind_to(prompt);
        inner.turns.gap = false;
        self.save_turns(&inner);
        retire_agent(&mut inner);
        let mut records: Vec<ThreadRecord> = self
            .append(
                &mut inner,
                ThreadEvent::Rewound(RewoundEvent {
                    to: prompt,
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
        let sent = match text {
            Some(text) => {
                let (started, sent) = self.start_prompt(
                    &mut inner,
                    atur_agent::UserPrompt {
                        text,
                        images: Vec::new(),
                    },
                    Vec::new(),
                );
                records.extend(started);
                sent
            }
            None => Ok(()),
        };
        self.save(&inner);
        self.publish(&mut inner, &records);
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
        if busy(&inner) {
            return Err(refuse("The agent is working: stop it first"));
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
            (theirs.starts_with(&mine) || mine.starts_with(&theirs)) && busy(&other.peek())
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
        let end = all
            .iter()
            .find(|record| {
                record.seq > mark.prompt && matches!(record.event, ThreadEvent::TurnFinished(_))
            })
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
    ) -> (Vec<ThreadRecord>, Result<(), ServerError>) {
        let mut records = Vec::new();
        // Before the agent sees the prompt: the files as they are now.
        let beginning = self.turn_begins(inner);
        let prompt_record = self.append(
            inner,
            ThreadEvent::Prompt(PromptEvent {
                // The agent gets all of it; the record keeps what apps accept.
                text: convert::cut_to(prompt.text.clone(), muxy_protocol::MAX_EVENT_TEXT),
                images: shown,
                steer: false,
            }),
        );
        if let Some(record) = prompt_record {
            let seq = record.seq;
            records.push(record);
            if let Some(beginning) = beginning {
                records.extend(self.turn_recorded(inner, seq, beginning));
            }
        }
        let mut sent = self.send_prompt(inner, prompt.clone());
        if sent.is_err() && !inner.discarded {
            // The agent may have exited before its exit was recorded.
            inner.generation += 1;
            inner.agent = None;
            sent = self.send_prompt(inner, prompt);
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
    ) -> (Vec<ThreadRecord>, Result<(), ServerError>) {
        // An agent that died before its exit was recorded takes no steer:
        // the prompt starts a new one instead.
        let alive = inner
            .agent
            .as_ref()
            .is_some_and(|agent| agent.steer(prompt.clone()).is_ok());
        if !alive {
            inner.generation += 1;
            inner.agent = None;
            return self.start_prompt(inner, prompt, shown);
        }
        let mut records = Vec::new();
        records.extend(self.append(
            inner,
            ThreadEvent::Prompt(PromptEvent {
                text: convert::cut_to(prompt.text.clone(), muxy_protocol::MAX_EVENT_TEXT),
                images: shown,
                steer: true,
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
        {
            return Vec::new();
        }
        let next = inner.queue.prompts.remove(0);
        let mut records: Vec<ThreadRecord> = self.queue_changed(inner).into_iter().collect();
        let (sent_records, sent) = self.start_prompt(inner, next.prompt, next.shown);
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
                let mut records: Vec<ThreadRecord> =
                    self.queue_changed(&mut inner).into_iter().collect();
                let (sent_records, sent) = if busy(&inner) {
                    self.steer_locked(&mut inner, queued.prompt, queued.shown)
                } else {
                    self.start_prompt(&mut inner, queued.prompt, queued.shown)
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
    pub(crate) fn interrupt(&self) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if !inner.queue.prompts.is_empty() && !inner.queue.paused {
            inner.queue.paused = true;
            let records: Vec<ThreadRecord> = self.queue_changed(&mut inner).into_iter().collect();
            self.publish(&mut inner, &records);
        }
        if let Some(agent) = &inner.agent {
            agent.interrupt().map_err(|error| {
                ServerError::new(ErrorCode::BadRequest, format!("the agent stopped: {error}"))
            })?;
        }
        Ok(())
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
        let records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                    id: approval.to_owned(),
                    decision: Some(decision),
                }),
            )
            .into_iter()
            .collect();
        self.unblock(&mut inner);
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
        let records: Vec<_> = self
            .append(
                &mut inner,
                ThreadEvent::QuestionResolved(QuestionResolvedEvent {
                    id: question.to_owned(),
                    answered,
                }),
            )
            .into_iter()
            .collect();
        self.unblock(&mut inner);
        self.publish(&mut inner, &records);
        Ok(())
    }

    /// The agent works on once nothing waits for the user.
    fn unblock(&self, inner: &mut Inner) {
        if inner.pending.is_empty()
            && inner.questions.is_empty()
            && inner.state == AgentState::Blocked
        {
            inner.state = AgentState::Working;
            self.report(inner, false);
        }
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
        let reply = Message::Reply {
            id: request,
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: info(&inner),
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
    pub(crate) fn hand_off(&self, terminal: SessionId) -> Result<Option<AgentRun>, ServerError> {
        let mut inner = self.lock();
        can_hand_off(&inner, self.id)?;
        inner.meta.terminal = Some(terminal);
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            inner.meta.terminal = None;
            return Err(super::storage(&error));
        }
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
        inner.pending.clear();
        inner.questions.clear();
        inner.state = AgentState::Idle;
        self.report(&inner, false);
        let mut records = self.end_open_turn(&mut inner, false);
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
    /// turn ends; the next prompt starts it again, continuing its session.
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
        if busy(&inner) {
            inner.restart = true;
        } else {
            retire_agent(&mut inner);
        }
        let records: Vec<_> = self
            .append(&mut inner, ThreadEvent::Configured(settings))
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
        Ok(())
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

    /// Stops the agent; the next prompt starts it again.
    pub(super) fn stop_agent(&self) {
        let mut inner = self.lock();
        inner.restart = false;
        inner.unstarted = 0;
        inner.generation += 1;
        if let Some(agent) = inner.agent.take() {
            agent.stop();
        }
        inner.pending.clear();
        inner.questions.clear();
        inner.state = AgentState::Idle;
        self.report(&inner, false);
        let records = self.end_open_turn(&mut inner, false);
        if !records.is_empty() {
            self.save(&inner);
        }
        self.publish(&mut inner, &records);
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
                    self.unblock(inner);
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
                Reported::Stored(event) => {
                    records.extend(self.append(&mut inner, event));
                    continue;
                }
                Reported::Agent(event) => event,
            };
            match &event {
                atur_agent::ThreadEvent::ApprovalResolved(id) => {
                    records.extend(self.approval_withdrawn(&mut inner, &id.0));
                    continue;
                }
                // Becomes the turn's end when the turn finishes.
                atur_agent::ThreadEvent::Checkpoint { token } => {
                    if muxy_protocol::is_agent_argument(token) {
                        inner.turns.pending_end = Some(token.clone());
                    }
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
                ThreadEvent::Title(title) => {
                    inner.meta.title.clone_from(&title.text);
                    self.save(&inner);
                    if let Err(error) = self.context.catalog.set_thread_title(self.id, &title.text)
                    {
                        log::error!("thread {:x} title: {error}", self.id.get());
                    }
                }
                ThreadEvent::TurnStarted(_) => {
                    inner.state = AgentState::Working;
                    inner.unstarted = inner.unstarted.saturating_sub(1);
                    self.cut_applied(&mut inner);
                }
                ThreadEvent::ApprovalRequested(approval) => {
                    if inner.pending.len() < MAX_THREAD_RECORDS {
                        inner.pending.push(approval.clone());
                    }
                    inner.state = AgentState::Blocked;
                }
                ThreadEvent::TurnFinished(_) | ThreadEvent::Exited(_) => {
                    records.extend(self.withdraw_waiting(&mut inner));
                    if matches!(event, ThreadEvent::TurnFinished(_)) {
                        inner.state = AgentState::Done;
                        completed = true;
                    } else {
                        inner.state = AgentState::Idle;
                        // The next prompt starts the agent again.
                        inner.agent = None;
                        inner.unstarted = 0;
                    }
                }
                _ => {}
            }
            records.extend(self.append_in_turn(&mut inner, event));
        }
        if completed || inner.state != before {
            self.report(&inner, completed);
        }
        if inner.restart && !busy(&inner) {
            // Settings changed during the turn.
            retire_agent(&mut inner);
        }
        if let Some(thread) = self.me.upgrade() {
            records.extend(thread.run_queue(&mut inner));
        }
        if inner.state != before && inner.state != AgentState::Working {
            // Keeps the turn's time across a restart.
            self.save(&inner);
        }
        self.publish(&mut inner, &records);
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
    fn store_images(&self, events: Vec<atur_agent::ThreadEvent>, generation: u64) -> Vec<Reported> {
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
                    Some(Reported::Stored(
                        self.context.images.event(folder, item, image),
                    ))
                }
                event => Some(Reported::Agent(event)),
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
            | ThreadEvent::ApprovalRequested(_)
            | ThreadEvent::ApprovalResolved(_)
            | ThreadEvent::QuestionRequested(_)
            | ThreadEvent::QuestionResolved(_)
            | ThreadEvent::Linked(_)
            | ThreadEvent::Title(_)
            | ThreadEvent::Warning(_)
            | ThreadEvent::Checkpoint(_)
            | ThreadEvent::Rewound(_)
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

/// A turn runs or a prompt waits for one, so the agent must not stop yet.
fn busy(inner: &Inner) -> bool {
    inner.unstarted > 0 || matches!(inner.state, AgentState::Working | AgentState::Blocked)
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
}

fn can_hand_off(inner: &Inner, id: SessionId) -> Result<Handing, ServerError> {
    let meta = &inner.meta;
    if inner.discarded {
        return Err(ServerError::unknown_session(id));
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
