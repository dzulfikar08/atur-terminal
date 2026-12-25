//! Agent threads: sessions that drive a coding agent through its structured
//! protocol instead of a terminal.
//!
//! Each thread is a folder under `<sessions>/threads/<id>`: `meta.json` (the
//! agent, its model and access, its own session ID, the title) and the
//! records of [`atur_thread_store::ThreadLog`]. The agent process runs only
//! while the thread is in use: after the agent exits or the server restarts,
//! the next prompt starts it again on the same agent session.

mod agents;
pub(crate) mod children;
mod convert;
pub(crate) mod discover;
pub(crate) mod find;
pub(crate) mod handoff;
pub(crate) mod images;
mod live;
pub(crate) mod logo;
mod orphan;
pub(crate) mod process;
pub(crate) mod pull_requests;
pub(crate) mod t3;
pub(crate) mod t3_tasks;
pub(crate) mod turns;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use muxy_protocol::{AgentOption, ErrorCode, SessionId, SessionInfo, StartThread};
use serde::{Deserialize, Serialize};

use crate::ServerError;
use crate::activity::Activity;
use crate::catalog::Catalog;

pub(crate) use convert::weight;
use live::Work;
pub(crate) use live::pull_requests::too_many as too_many_pull_requests;
pub(crate) use live::{FromThread, Handing, Thread, check_prompt_images, rank};

/// How long all agents together get to end when the server stops: they are
/// killed before. The app waits 10 s for the server.
const STOP_ALL: Duration = Duration::from_secs(5);

/// How often idle threads are looked for.
const SWEEP: Duration = Duration::from_secs(60);
/// How often images no thread uses are looked for.
const IMAGE_SWEEP: Duration = Duration::from_hours(1);

/// The file in the threads' folder that says the server stopped its agents
/// before it ended.
const STOPPED: &str = "stopped";

type Loaded = Mutex<BTreeMap<SessionId, Arc<Thread>>>;

/// What a thread keeps besides its records.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Meta {
    pub(crate) info: SessionInfo,
    pub(crate) provider: muxy_protocol::AgentProvider,
    #[serde(default)]
    pub(crate) model: Option<String>,
    /// The reasoning effort; the model's default when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
    /// Claude Code's fast mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) fast: bool,
    pub(crate) access: muxy_protocol::AgentAccess,
    /// Plan mode: the agent proposes a plan and changes nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) plan: bool,
    /// The agent's own session, which a restarted agent continues.
    #[serde(default)]
    pub(crate) agent_session: Option<String>,
    #[serde(default)]
    pub(crate) title: String,
    /// The user renamed the thread: titles the agent reports no longer
    /// replace it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) title_set_by_user: bool,
    /// The terminal session the conversation was handed to; the thread
    /// takes no prompts until it is taken back.
    #[serde(default)]
    pub(crate) terminal: Option<SessionId>,
    /// Where the agent keeps its sessions (`CLAUDE_CONFIG_DIR`,
    /// `CODEX_HOME`) when it isn't where the server's environment says: a
    /// thread continuing a terminal's agent uses the terminal's folder.
    #[serde(default)]
    pub(crate) home: Option<discover::AgentHome>,
    /// What the thread works on, such as an issue.
    #[serde(default)]
    pub(crate) link: Option<muxy_protocol::ThreadLink>,
    /// The automation that started the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<muxy_protocol::ThreadOrigin>,
    /// The other app's conversation it continues (T3 Code's thread ID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) imported_from: Option<String>,
    /// When its latest record happened, in Unix milliseconds. Saved at the
    /// end of each turn; 0 in a `meta.json` saved before it.
    #[serde(default)]
    pub(crate) updated: u64,
    /// How many prompts wait in the queue, which lives in memory: a server
    /// that starts again says they were lost.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) queued: usize,
    /// How many tasks the agent ran in the background; a server that starts
    /// again tells the user they are gone.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) background: u32,
    /// Where the agent's session is cut when it starts next: after a rewind
    /// or in a fork, until its first turn started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cut: Option<Cut>,
    /// The thread whose agent started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) maker: Option<children::Maker>,
    /// Whether what other threads send waits for the user.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) hold: children::Hold,
    /// The pull requests it links to, and what their watch told it.
    #[serde(
        default,
        rename = "pull_requests",
        skip_serializing_if = "pull_requests::Pulls::is_empty"
    )]
    pub(crate) pulls: pull_requests::Pulls,
}

/// A conversation continued only up to the end of one of its turns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Cut {
    /// The agent's name for the end of the turn ([`atur_agent::ThreadEvent::Checkpoint`]).
    pub(crate) token: String,
    /// The conversation becomes a session of its own: a fork. Without it
    /// the same session goes on, from the cut.
    #[serde(default)]
    pub(crate) fork: bool,
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Deletes the copies of the folder a thread made, from its repository:
/// they would stay there for good otherwise. Nothing is tried for a thread
/// that never made one.
fn prune_snapshots(folder: &Path, id: SessionId) {
    use std::os::unix::ffi::OsStrExt;
    if !turns::Turns::exists(folder) {
        return;
    }
    let Ok(bytes) = fs::read(folder.join("meta.json")) else {
        return;
    };
    let Ok(meta) = serde_json::from_slice::<Meta>(&bytes) else {
        return;
    };
    let directory = Path::new(std::ffi::OsStr::from_bytes(&meta.info.directory.0));
    crate::git::checkpoint::prune(directory, id);
}

/// The conversation of another app a new thread continues: its ID there
/// and its earlier turns, recorded before the agent starts.
#[derive(Debug, Default)]
pub(crate) struct Imported {
    /// The other app's conversation, `None` for a fork.
    pub(crate) source: Option<String>,
    pub(crate) history: Vec<(u64, muxy_protocol::ThreadEvent)>,
    /// What a fork takes from its original.
    pub(crate) fork: Option<live::Fork>,
}

/// What lookups across threads need from each thread's `meta.json`, read
/// once and then kept up to date, so a request reads no folders.
#[derive(Debug)]
pub(crate) struct Index {
    root: PathBuf,
    /// `None` until first needed.
    entries: Mutex<Option<BTreeMap<SessionId, IndexEntry>>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct IndexEntry {
    agent_session: Option<String>,
    terminal: Option<SessionId>,
    imported_from: Option<String>,
    updated: u64,
    background: u32,
    made: Option<children::Made>,
    /// A turn runs, as far as this server knows; not saved.
    busy: bool,
    /// The end of the server before this one holds it.
    crashed: bool,
    /// Its pull requests, when a watch has something to do.
    pulls: Option<pull_requests::Pulls>,
    /// Its latest pull request, as last read.
    badge: Option<muxy_protocol::PullRequestBadge>,
}

impl Index {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            entries: Mutex::new(None),
        }
    }

    fn with<R>(&self, read: impl FnOnce(&BTreeMap<SessionId, IndexEntry>) -> R) -> R {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entries = entries.get_or_insert_with(|| self.load());
        read(entries)
    }

    fn load(&self) -> BTreeMap<SessionId, IndexEntry> {
        let Ok(folders) = fs::read_dir(&self.root) else {
            return BTreeMap::new();
        };
        folders
            .filter_map(Result::ok)
            .filter_map(|folder| {
                let meta: Meta =
                    serde_json::from_slice(&fs::read(folder.path().join("meta.json")).ok()?)
                        .ok()?;
                let mut entry = IndexEntry::of(&meta);
                if entry.updated == 0 {
                    entry.updated = last_activity(&folder.path());
                }
                Some((meta.info.id, entry))
            })
            .collect()
    }

    /// Takes a thread's saved details. Before the index is first read, the
    /// folder already holds them.
    pub(crate) fn update(&self, meta: &Meta) {
        if let Some(entries) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            let busy = entries.get(&meta.info.id).is_some_and(|entry| entry.busy);
            let entry = IndexEntry {
                busy,
                ..IndexEntry::of(meta)
            };
            entries.insert(meta.info.id, entry);
        }
    }

    /// Notes a thread's latest record, between saves of its `meta.json`.
    pub(crate) fn touch(&self, id: SessionId, updated: u64) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|entries| entries.get_mut(&id))
        {
            entry.updated = entry.updated.max(updated);
        }
    }

    /// When each thread's latest record happened, in Unix milliseconds.
    pub(crate) fn updated(&self) -> HashMap<SessionId, u64> {
        self.with(|entries| {
            entries
                .iter()
                .map(|(id, entry)| (*id, entry.updated))
                .collect()
        })
    }

    /// The threads whose agents run something in the background, and how
    /// many tasks each.
    pub(crate) fn background(&self) -> HashMap<SessionId, u32> {
        self.with(|entries| {
            entries
                .iter()
                .filter(|(_, entry)| entry.background > 0)
                .map(|(id, entry)| (*id, entry.background))
                .collect()
        })
    }

    /// The threads whose pull requests a watch looks at, with them.
    pub(crate) fn watching(&self) -> Vec<(SessionId, pull_requests::Pulls)> {
        self.with(|entries| {
            entries
                .iter()
                .filter_map(|(id, entry)| Some((*id, entry.pulls.clone()?)))
                .collect()
        })
    }

    /// Each thread's latest pull request, as last read.
    pub(crate) fn pull_request_badges(
        &self,
    ) -> HashMap<SessionId, muxy_protocol::PullRequestBadge> {
        self.with(|entries| {
            entries
                .iter()
                .filter_map(|(id, entry)| Some((*id, entry.badge?)))
                .collect()
        })
    }

    /// The threads `maker` started.
    pub(crate) fn made_by(&self, maker: SessionId) -> Vec<(SessionId, children::Made)> {
        self.made(|made| made.by == maker)
    }

    /// The children with reports `parent` hasn't got.
    pub(crate) fn due_to(&self, parent: SessionId) -> Vec<SessionId> {
        let due = self.made(|made| made.by == parent && made.due);
        due.into_iter().map(|(id, _)| id).collect()
    }

    /// Whether any child has a report for `parent`.
    pub(crate) fn owes(&self, parent: SessionId) -> bool {
        self.with(|entries| {
            entries
                .values()
                .filter_map(|entry| entry.made)
                .any(|made| made.by == parent && made.due)
        })
    }

    /// Whether a wait of `parent` took reports that aren't settled.
    pub(crate) fn took(&self, parent: SessionId) -> bool {
        !self.taken_by(parent).is_empty()
    }

    /// The children whose reports a wait of `parent` took.
    pub(crate) fn taken_by(&self, parent: SessionId) -> Vec<SessionId> {
        let taken = self.made(|made| made.by == parent && made.taken);
        taken.into_iter().map(|(id, _)| id).collect()
    }

    /// The children that have, or will have, something for their parents:
    /// each with its parent.
    pub(crate) fn owing(&self) -> Vec<(SessionId, SessionId)> {
        let owing = self.made(|made| made.open || made.due || made.taken);
        owing.into_iter().map(|(id, made)| (id, made.by)).collect()
    }

    /// Notes whether a turn of the thread runs.
    pub(crate) fn note_busy(&self, id: SessionId, busy: bool) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entries = entries.get_or_insert_with(|| self.load());
        if let Some(entry) = entries.get_mut(&id) {
            entry.busy = busy;
        }
    }

    /// The threads above `id`: the one that started it, the one that
    /// started that, and so on.
    pub(crate) fn above(&self, id: SessionId) -> Vec<SessionId> {
        self.with(|entries| above(entries, id))
    }

    /// The thread at the top of the tree `id` is in.
    pub(crate) fn root_of(&self, id: SessionId) -> SessionId {
        self.above(id).last().copied().unwrap_or(id)
    }

    /// The threads below `id`, on all levels, that the end of the server
    /// before this one holds.
    pub(crate) fn crashed_below(&self, id: SessionId) -> Vec<SessionId> {
        self.with(|entries| {
            entries
                .iter()
                .filter(|(key, entry)| entry.crashed && above(entries, **key).contains(&id))
                .map(|(key, _)| *key)
                .collect()
        })
    }

    /// How many threads below `root`, on all levels, work.
    pub(crate) fn working_below(&self, root: SessionId) -> usize {
        self.with(|entries| {
            entries
                .iter()
                .filter(|(_, entry)| entry.made.is_some_and(|made| made.open || entry.busy))
                .filter(|(id, _)| above(entries, **id).last() == Some(&root))
                .count()
        })
    }

    /// The parent of each thread that was delegated to.
    pub(crate) fn parents(&self) -> HashMap<SessionId, SessionId> {
        let children = self.made(|made| made.child);
        children
            .into_iter()
            .map(|(id, made)| (id, made.by))
            .collect()
    }

    fn made(&self, which: impl Fn(&children::Made) -> bool) -> Vec<(SessionId, children::Made)> {
        self.with(|entries| {
            entries
                .iter()
                .filter_map(|(id, entry)| Some((*id, entry.made.filter(&which)?)))
                .collect()
        })
    }

    fn remove(&self, id: SessionId) {
        if let Some(entries) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            entries.remove(&id);
        }
    }

    /// The thread that continues the agent session `agent_session`.
    pub(crate) fn owner_of(&self, agent_session: &str) -> Option<SessionId> {
        self.with(|entries| {
            entries
                .iter()
                .find(|(_, entry)| entry.agent_session.as_deref() == Some(agent_session))
                .map(|(id, _)| *id)
        })
    }

    /// The thread whose conversation `terminal` has.
    pub(crate) fn handed_to(&self, terminal: SessionId) -> Option<SessionId> {
        self.with(|entries| {
            entries
                .iter()
                .find(|(_, entry)| entry.terminal == Some(terminal))
                .map(|(id, _)| *id)
        })
    }

    /// The terminal `thread`'s conversation was handed to.
    #[cfg(test)]
    pub(crate) fn terminal_of(&self, thread: SessionId) -> Option<SessionId> {
        self.with(|entries| entries.get(&thread).and_then(|entry| entry.terminal))
    }
}

/// The threads above `id`, the closest first.
fn above(entries: &BTreeMap<SessionId, IndexEntry>, id: SessionId) -> Vec<SessionId> {
    /// More than threads can nest, should a file say otherwise.
    const LEVELS: usize = 16;
    let up = |id: &SessionId| Some(entries.get(id)?.made?.by);
    std::iter::successors(up(&id), up).take(LEVELS).collect()
}

impl Meta {
    /// How the thread's agent runs.
    pub(crate) fn settings(&self) -> muxy_protocol::ThreadSettings {
        muxy_protocol::ThreadSettings {
            model: self.model.clone(),
            effort: self.effort.clone(),
            fast: self.fast,
            access: self.access,
            plan: self.plan,
        }
    }

    fn set_settings(&mut self, settings: muxy_protocol::ThreadSettings) {
        self.model = settings.model;
        self.effort = settings.effort;
        self.fast = settings.fast;
        self.access = settings.access;
        self.plan = settings.plan;
    }
}

impl IndexEntry {
    fn of(meta: &Meta) -> Self {
        Self {
            agent_session: meta.agent_session.clone(),
            terminal: meta.terminal,
            imported_from: meta.imported_from.clone(),
            updated: meta.updated,
            background: meta.background,
            made: meta.maker.as_ref().map(children::Made::of),
            busy: false,
            crashed: meta.hold.reason == Some(muxy_protocol::HeldReason::ServerDied),
            pulls: meta.pulls.watched().then(|| meta.pulls.clone()),
            badge: meta.pulls.badge(),
        }
    }
}

/// When a thread saved before [`Meta::updated`] last did something, in Unix
/// milliseconds, or 0: the time of its newest record, which imports keep
/// from the conversation they came from. Only a thread with no record
/// time falls back to the newest file in its folder, never `meta.json`,
/// which every save and import rewrites.
fn last_activity(folder: &Path) -> u64 {
    if let Some(time) = atur_thread_store::last_record_time(folder).filter(|time| *time > 0) {
        return time;
    }
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|file| {
            !file
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("meta.json"))
        })
        .filter_map(|file| file.metadata().ok()?.modified().ok())
        .filter_map(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .max()
        .unwrap_or(0)
}

/// The server's threads: those in use, and the folders of all of them.
#[derive(Debug)]
pub(crate) struct Threads {
    root: PathBuf,
    /// A folder this server made for itself and removes when it stops.
    temporary: bool,
    agents: Arc<agents::Agents>,
    /// Another T3 Code database than the user's own, as tests use.
    pub(crate) t3_database: Mutex<Option<PathBuf>>,
    activity: Arc<Activity>,
    catalog: Arc<Catalog>,
    loaded: Arc<Loaded>,
    pub(crate) index: Arc<Index>,
    images: Arc<images::Images>,
    work: Sender<Work>,
    worker: Option<JoinHandle<()>>,
    pub(crate) children: Arc<children::Children>,
    /// Taken by the worker of [`Threads::serve_children`].
    children_jobs: Mutex<Option<children::Jobs>>,
    /// The server before this one stopped its agents ([`STOPPED`]).
    after_stop: bool,
    /// This one did.
    stopped: std::sync::atomic::AtomicBool,
}

impl Threads {
    pub(crate) fn open(root: PathBuf, activity: Arc<Activity>, catalog: Arc<Catalog>) -> Self {
        // The folder appears with the first thread.
        Self::new(root, false, activity, catalog)
    }

    fn new(root: PathBuf, temporary: bool, activity: Arc<Activity>, catalog: Arc<Catalog>) -> Self {
        let loaded: Arc<Loaded> = Arc::default();
        let (work, queue) = mpsc::channel();
        let sweeping = Arc::downgrade(&loaded);
        let images = Arc::new(images::Images::new(&root));
        let sweeping_images = Arc::downgrade(&images);
        let worker = std::thread::Builder::new()
            .name("threads".into())
            .spawn(move || background(&queue, &sweeping, &sweeping_images))
            .map_err(|error| log::error!("threads seal in the foreground: {error}"))
            .ok();
        let (children, children_jobs) = children::Children::new();
        Self {
            // Gone from here on: a server that dies leaves none.
            after_stop: fs::remove_file(root.join(STOPPED)).is_ok(),
            stopped: std::sync::atomic::AtomicBool::new(false),
            children,
            children_jobs: Mutex::new(Some(children_jobs)),
            agents: Arc::new(agents::Agents::new(&root)),
            t3_database: Mutex::default(),
            index: Arc::new(Index::new(root.clone())),
            images,
            root,
            temporary,
            activity,
            catalog,
            loaded,
            work,
            worker,
        }
    }

    /// New Claude threads use `folder` as their config folder.
    pub(crate) fn with_claude_home(mut self, folder: Option<PathBuf>) -> Self {
        // Called right after opening, before anything holds the agents.
        let mut agents = agents::Agents::new(&self.root);
        agents.set_claude_home(folder);
        // Each agent's models, ready by the time an app asks.
        agents.probe();
        self.agents = Arc::new(agents);
        self
    }

    /// Threads of a server without saved state, in a temporary folder.
    pub(crate) fn temporary(activity: Arc<Activity>, catalog: Arc<Catalog>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("atur-threads-{}-{unique}", std::process::id()));
        Self::new(root, true, activity, catalog)
    }

    fn folder(&self, id: SessionId) -> PathBuf {
        folder(&self.root, id)
    }

    /// Whether a thread's records were saved under `id` in `root`, before
    /// the server's threads are open.
    pub(crate) fn saved_in(root: &Path, id: SessionId) -> bool {
        folder(root, id).join("meta.json").is_file()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, Arc<Thread>>> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn agents(&self) -> Vec<AgentOption> {
        self.agents.options()
    }

    pub(crate) fn any_agent_available(&self) -> bool {
        self.agents.any_available()
    }

    /// Fails when the server can't run `provider` now.
    pub(crate) fn ensure_agent(
        &self,
        provider: muxy_protocol::AgentProvider,
    ) -> Result<(), ServerError> {
        self.agents.ensure(provider)
    }

    /// The command that continues a thread's agent session in a terminal.
    pub(crate) fn terminal_command(&self, handing: &Handing) -> Result<String, ServerError> {
        self.agents.terminal_command(handing)
    }

    /// Where a terminal's agent keeps its sessions: its own environment's
    /// folders, or the server's when that can't be read.
    pub(crate) fn session_places(&self, agent: Option<&process::AgentProcess>) -> discover::Places {
        self.agents.session_places(agent)
    }

    /// T3 Code's database on this computer, if it has one.
    pub(crate) fn t3_database(&self) -> Option<PathBuf> {
        if let Some(path) = self
            .t3_database
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Some(path);
        }
        t3::database()
    }

    /// Gives agents started from now on Atur's own tools, which reach the
    /// server on `socket`.
    pub(crate) fn offer_tools(&self, program: PathBuf, socket: PathBuf) {
        self.agents.offer_tools(program, socket);
    }

    /// Where a new thread of `provider` keeps its agent's sessions.
    pub(crate) fn default_home(
        &self,
        provider: muxy_protocol::AgentProvider,
    ) -> Option<discover::AgentHome> {
        self.agents.default_home(provider)
    }

    /// Gives a thread its conversation back when the terminal it was handed
    /// to ended.
    pub(crate) fn terminal_ended(&self, terminal: SessionId, catalog: &Catalog) {
        let Some(id) = self.index.handed_to(terminal) else {
            return;
        };
        if !catalog.is_thread(id) {
            return;
        }
        match self.get(id).and_then(|thread| thread.take_back()) {
            Ok(_) => {}
            Err(error) => log::error!("thread {:x} stays with its terminal: {error}", id.get()),
        }
    }

    /// Whether a thread's records were saved under `id`.
    pub(crate) fn saved(&self, id: SessionId) -> bool {
        Self::saved_in(&self.root, id)
    }

    /// Refuses settings the agent of a new thread doesn't have. What it takes
    /// over unchanged `from` the thread that starts it works there already,
    /// listed or not.
    pub(crate) fn check_settings(
        &self,
        request: &StartThread,
        from: Option<&muxy_protocol::ThreadSettings>,
    ) -> Result<(), ServerError> {
        let settings = muxy_protocol::ThreadSettings {
            model: request.model.clone(),
            effort: request.effort.clone(),
            fast: request.fast,
            access: request.access,
            plan: request.plan,
        };
        if from == Some(&settings) {
            return Ok(());
        }
        self.agents.check_settings(request.agent, from, &settings)
    }

    /// Starts a thread and its agent, with the earlier turns of the
    /// conversation it continues, if `imported`, recorded first. The first
    /// prompt is up to the caller.
    pub(crate) fn start(
        &self,
        info: SessionInfo,
        request: &StartThread,
        title: String,
        home: Option<discover::AgentHome>,
        imported: Option<Imported>,
        maker: Option<children::Maker>,
    ) -> Result<Arc<Thread>, ServerError> {
        // An imported conversation's agent starts at its first prompt, so a
        // whole import doesn't start an agent for each.
        let dormant = imported.is_some();
        // An imported conversation keeps the model it had.
        if !dormant {
            let from = maker.as_ref().and_then(|maker| maker.settings.as_ref());
            self.check_settings(request, from)?;
        }
        let (imported_from, history, fork) = imported
            .map_or((None, Vec::new(), None), |imported| {
                (imported.source, imported.history, imported.fork)
            });
        let meta = Meta {
            info,
            provider: request.agent,
            model: request.model.clone(),
            effort: request.effort.clone(),
            fast: request.fast,
            access: request.access,
            plan: request.plan,
            agent_session: request.resume.clone(),
            title,
            title_set_by_user: maker.as_ref().is_some_and(|maker| maker.named),
            terminal: None,
            // As resolved now, so a server restarted with another
            // environment still finds the session; a thread saved before
            // this field keeps following the server's environment.
            home: home.or_else(|| self.agents.default_home(request.agent)),
            link: request.link.clone(),
            origin: request.origin.as_deref().cloned(),
            imported_from,
            updated: 0,
            queued: 0,
            background: 0,
            cut: fork.as_ref().map(|fork| Cut {
                token: fork.token.clone(),
                fork: true,
            }),
            maker,
            hold: children::Hold::default(),
            pulls: pull_requests::Pulls::default(),
        };
        let id = meta.info.id;
        // Check the agent before anything is written.
        self.agents.ensure(meta.provider)?;
        let folder = self.folder(id);
        let thread = Thread::create(folder.clone(), meta, self.context())
            .map_err(|error| storage(&error))?;
        let recorded = thread
            .record_history(history)
            .and_then(|()| fork.map_or(Ok(()), |fork| thread.record_fork(fork)));
        if let Err(error) = recorded {
            thread.discard();
            let _ = atur_thread_store::ThreadLog::remove(&folder);
            return Err(storage(&error));
        }
        // Before its agent runs, which may ask for its thread at once: it
        // must find this one instead of loading another.
        self.lock().insert(id, Arc::clone(&thread));
        if !dormant && let Err(error) = thread.ensure_agent() {
            self.lock().remove(&id);
            thread.discard();
            let _ = atur_thread_store::ThreadLog::remove(&folder);
            return Err(error);
        }
        Ok(thread)
    }

    /// The thread that continues another app's conversation `source`, or
    /// its agent session `agent_session`.
    pub(crate) fn continuing(&self, source: &str, agent_session: &str) -> Option<SessionId> {
        self.index.with(|entries| {
            entries
                .iter()
                .find(|(_, entry)| entry.imported_from.as_deref() == Some(source))
                .or_else(|| {
                    entries
                        .iter()
                        .find(|(_, entry)| entry.agent_session.as_deref() == Some(agent_session))
                })
                .map(|(id, _)| *id)
        })
    }

    /// A thread in use, or one loaded from its folder.
    pub(crate) fn get(&self, id: SessionId) -> Result<Arc<Thread>, ServerError> {
        let mut loaded = self.lock();
        if let Some(thread) = loaded.get(&id) {
            return Ok(Arc::clone(thread));
        }
        if !self.saved(id) {
            return Err(ServerError::unknown_session(id));
        }
        let thread =
            Thread::load(self.folder(id), self.context()).map_err(|error| storage(&error))?;
        loaded.insert(id, Arc::clone(&thread));
        Ok(thread)
    }

    /// Stops the thread's agent and deletes its records.
    pub(crate) fn discard(&self, id: SessionId) {
        // Held until the folder is gone, so a concurrent `get` can't load it
        // again.
        let mut loaded = self.lock();
        if let Some(thread) = loaded.remove(&id) {
            thread.discard();
        }
        self.index.remove(id);
        let folder = self.folder(id);
        // Named only in the folder.
        let orphan = orphan::Orphan::left_in(&folder);
        prune_snapshots(&folder, id);
        self.images
            .remove_thread(&folder, || atur_thread_store::ThreadLog::remove(&folder));
        drop(loaded);
        self.activity.remove(id);
        if let Some(orphan) = orphan
            && let Err(error) = std::thread::Builder::new()
                .name(format!("thread-orphan-{:x}", id.get()))
                .spawn(move || orphan.end())
        {
            log::error!("thread {:x}: its agent goes on: {error}", id.get());
        }
    }

    /// Ends the agents a killed server left running, also of threads nobody
    /// opens, a few at a time. Loading a thread does it; prompts wait as they
    /// do then. Takes a while.
    pub(crate) fn end_orphans(&self) {
        const AT_ONCE: usize = 4;
        /// Longer than one takes to be killed.
        const WAIT: Duration = Duration::from_secs(10);
        let left: Vec<SessionId> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name();
                let id = SessionId::new(u64::from_str_radix(name.to_str()?, 16).ok()?)?;
                orphan::Orphan::left_in(&self.folder(id)).map(|_| id)
            })
            .collect();
        for some in left.chunks(AT_ONCE) {
            if self.agents.stopping() {
                return;
            }
            let threads: Vec<_> = some
                .iter()
                .filter_map(|id| {
                    self.get(*id)
                        .map_err(|error| log::error!("thread {:x}: {error}", id.get()))
                        .ok()
                })
                .collect();
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline
                && !self.agents.stopping()
                && !threads.iter().all(|thread| thread.is_ready())
            {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Stops every agent for good and waits for them; the threads stay saved.
    pub(crate) fn stop_all(&self) {
        self.children.stop();
        self.agents.stop_starting();
        let threads: Vec<_> = self.lock().values().cloned().collect();
        // All at once, then one wait for all: a server that starts next must
        // not meet them at their sessions.
        let agents: Vec<_> = threads.iter().map(|thread| thread.stop_agent()).collect();
        let deadline = Instant::now() + STOP_ALL;
        for (thread, agent) in threads.iter().zip(agents) {
            let clean = agent.is_none_or(|agent| {
                let left = deadline.saturating_duration_since(Instant::now());
                agent.stop_and_wait(left) && agent.stopped_cleanly()
            });
            thread.agent_stopped(clean);
        }
        // Once: what is left of this server may be dropped after the next
        // one started.
        if !self.stopped.swap(true, std::sync::atomic::Ordering::AcqRel)
            && self.root.is_dir()
            && let Err(error) = fs::write(self.root.join(STOPPED), "")
        {
            log::error!("the next server takes this one for dead: {error}");
        }
    }

    fn context(&self) -> live::Context {
        live::Context {
            activity: Arc::clone(&self.activity),
            catalog: Arc::clone(&self.catalog),
            agents: Arc::clone(&self.agents),
            index: Arc::clone(&self.index),
            images: Arc::clone(&self.images),
            work: self.work.clone(),
            loaded: Arc::downgrade(&self.loaded),
            children: Arc::clone(&self.children),
        }
    }

    /// How many tasks each thread's agent runs in the background now. What
    /// the index keeps of a thread not loaded is from a server that died.
    pub(crate) fn background(&self) -> HashMap<SessionId, u32> {
        let mut background = self.index.background();
        let loaded = self.lock();
        background.retain(|id, _| loaded.contains_key(id));
        background
    }

    /// Up to `MAX_BLOB_CHUNK` bytes of an image a thread's records refer
    /// to, and its whole size. Reads no records.
    pub(crate) fn read_image(
        &self,
        id: SessionId,
        hash: &str,
        thumbnail: bool,
        offset: u64,
    ) -> Result<(Vec<u8>, u64), ServerError> {
        if !self.saved(id) {
            return Err(ServerError::unknown_session(id));
        }
        self.images
            .read(&self.folder(id), hash, thumbnail, offset)
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => {
                    ServerError::new(ErrorCode::SavedContentUnavailable, "no such image")
                }
                _ => storage(&error),
            })
    }

    #[cfg(test)]
    pub(crate) fn images(&self) -> &images::Images {
        &self.images
    }

    /// Waits for the background work queued so far.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        let (done, finished) = mpsc::channel();
        if self.work.send(Work::Flush(done)).is_ok() {
            let _ = finished.recv();
        }
    }

    /// Unloads the threads idle for long enough, as the worker does.
    #[cfg(test)]
    pub(crate) fn unload_idle(&self) {
        unload_idle(&self.loaded);
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self, id: SessionId) -> bool {
        self.lock().contains_key(&id)
    }
}

/// The threads' worker: compresses seals and unloads idle threads.
fn background(queue: &Receiver<Work>, loaded: &Weak<Loaded>, images: &Weak<images::Images>) {
    let mut swept = Instant::now();
    // The first image sweep runs a minute after the start.
    let mut images_swept = Instant::now()
        .checked_sub(IMAGE_SWEEP.saturating_sub(SWEEP))
        .unwrap_or_else(Instant::now);
    loop {
        let wait = SWEEP.saturating_sub(swept.elapsed());
        match queue.recv_timeout(wait) {
            Ok(Work::Seal(thread, job)) => seal(&thread, job),
            Ok(Work::Stop) => {
                // Seals queued before the stop, and those finishing them
                // queues in turn.
                while let Ok(work) = queue.try_recv() {
                    match work {
                        Work::Seal(thread, job) => seal(&thread, job),
                        #[cfg(test)]
                        Work::Flush(done) => {
                            let _ = done.send(());
                        }
                        Work::Stop => {}
                    }
                }
                return;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            #[cfg(test)]
            Ok(Work::Flush(done)) => {
                let _ = done.send(());
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if swept.elapsed() >= SWEEP {
            swept = Instant::now();
            match loaded.upgrade() {
                Some(loaded) => unload_idle(&loaded),
                None => return,
            }
        }
        if images_swept.elapsed() >= IMAGE_SWEEP {
            images_swept = Instant::now();
            if let Some(images) = images.upgrade() {
                images.sweep();
            }
        }
    }
}

/// Compresses a seal and hands it back. A panic while compressing fails the
/// seal instead of the worker, so the thread can seal again later.
fn seal(thread: &Weak<Thread>, job: atur_thread_store::SealJob) {
    let sealed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.compress()))
        .unwrap_or_else(|_| Err(io::Error::other("compressing panicked")));
    if let Some(thread) = thread.upgrade() {
        thread.finish_seal(sealed);
    }
}

/// Unloads idle threads and retries seals that failed.
fn unload_idle(loaded: &Loaded) {
    let mut loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
    // Only threads nothing else holds: every request gets its thread from
    // this map, under this lock.
    loaded.retain(|_, thread| !(Arc::strong_count(thread) == 1 && thread.unload_if_idle()));
    for thread in loaded.values() {
        thread.seal_now_if_due();
    }
}

impl Drop for Threads {
    fn drop(&mut self) {
        self.stop_all();
        // Seals queued before the stop are finished first.
        let _ = self.work.send(Work::Stop);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("the threads' worker panicked");
        }
        if self.temporary {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn folder(root: &Path, id: SessionId) -> PathBuf {
    root.join(format!("{:016x}", id.get()))
}

fn storage(error: &io::Error) -> ServerError {
    ServerError::new(
        ErrorCode::SavedContentUnavailable,
        format!("thread records: {error}"),
    )
}

#[cfg(test)]
mod tests;
