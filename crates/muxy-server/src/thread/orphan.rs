//! The agent of a server that was killed. Nothing stopped it, so it lives on
//! with what it runs in the background, and the thread's next prompt would
//! start another one on the same session beside it.
//!
//! `<thread>/process.json` therefore names the agent's process and the server
//! it belongs to, each by its PID and exactly when it started, as the system
//! counts it. A PID is used again only after its process is gone, so both
//! together name one process for as long as the system runs. Only an agent
//! whose server is gone is ended: a copy of the folder names the agent of a
//! server that still works with the original. What can't be read, or doesn't
//! match in full, is never signalled.
//!
//! Claude Code gives its background commands process groups of their own and
//! ends them on SIGTERM. When it can't any more, they are ended here, with
//! everything else that comes from the agent ([`Family`]), one process at a
//! time and never as a group, which could hold someone else's.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};

/// How long it gets to exit after SIGTERM, as `AgentRun` gives its own.
const GRACE: Duration = Duration::from_secs(3);
/// How long what it left gets after its own SIGTERM.
const REST_GRACE: Duration = Duration::from_secs(1);
/// How long the system may take to end them once killed.
const KILLED: Duration = Duration::from_secs(2);
const FILE: &str = "process.json";
const POLL: Duration = Duration::from_millis(100);

/// Names one process for certain.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProcessId {
    pid: u32,
    /// When it started: on Linux the boot's ID and the clock ticks since; on
    /// macOS the time in microseconds, which the system keeps from the start.
    started: String,
}

impl ProcessId {
    /// The process that has `pid` now. The caller makes sure that this is
    /// the one it means, such as a child it hasn't reaped.
    pub(crate) fn of(pid: u32) -> Option<Self> {
        Some(row(pid)?.id)
    }

    /// Whether it still runs.
    fn runs(&self) -> bool {
        Self::of(self.pid).is_some_and(|now| now == *self)
    }

    fn signal(&self, signal: Signal) {
        // Looked at right before: this process, or none.
        if self.runs()
            && let Some(pid) = i32::try_from(self.pid).ok().and_then(Pid::from_raw)
            && let Err(error) = kill_process(pid, signal)
        {
            log::warn!("process {} not signalled: {error}", self.pid);
        }
    }
}

/// What `process.json` holds.
#[derive(Debug, Serialize, Deserialize)]
struct Noted {
    agent: ProcessId,
    server: ProcessId,
}

fn noted(folder: &Path) -> Option<Noted> {
    serde_json::from_slice(&fs::read(folder.join(FILE)).ok()?).ok()
}

/// Names `agent` as this server's in the thread's folder. Not synced to
/// disk: after a power cut there is no process to find.
pub(crate) fn note(folder: &Path, agent: ProcessId) -> std::io::Result<()> {
    let server = ProcessId::of(std::process::id())
        .ok_or_else(|| std::io::Error::other("the server can't read its own process"))?;
    fs::write(
        folder.join(FILE),
        serde_json::to_vec(&Noted { agent, server })?,
    )
}

/// Takes the note back once the agent it names ended.
pub(crate) fn forget_ended(folder: &Path) {
    if noted(folder).is_some_and(|noted| !noted.agent.runs()) {
        let _ = fs::remove_file(folder.join(FILE));
    }
}

/// An agent that runs while its server doesn't.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Orphan(ProcessId);

impl Orphan {
    /// The one the thread's folder names, if there is one.
    pub(crate) fn left_in(folder: &Path) -> Option<Self> {
        let Noted { agent, server } = noted(folder)?;
        (!server.runs() && agent.runs()).then_some(Self(agent))
    }

    /// Ends it and everything that comes from it, which takes a while.
    /// Whether it exited by itself when asked, having ended its own work.
    pub(crate) fn end(self) -> bool {
        let mut family = Family::of(self.0.clone());
        if family.holds(std::process::id()) {
            // It started this server, such as by restarting the app.
            log::error!("agent {} isn't stopped: this server runs in it", self.0.pid);
            return false;
        }
        // On this Claude Code ends its background commands.
        self.0.signal(Signal::TERM);
        let exited = family.within(GRACE, |family| !family.has(&self.0));
        if exited {
            // What it left didn't hear of it.
            family.signal(Signal::TERM);
            family.within(REST_GRACE, Family::is_empty);
        }
        let deadline = Instant::now() + KILLED;
        while !family.is_empty() {
            if Instant::now() >= deadline {
                log::error!("agent {} of an earlier server doesn't end", self.0.pid);
                return false;
            }
            family.signal(Signal::KILL);
            std::thread::sleep(POLL);
            family.look();
        }
        exited
    }
}

/// A process as the system lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Row {
    id: ProcessId,
    parent: u32,
    group: u32,
}

/// An agent and what comes from it: its children and theirs, and the other
/// members of the process groups they lead or led, whose parents may have
/// exited. What left both its parent and such a group can't be told from
/// others' processes and is left alone.
struct Family {
    /// Those that ran at the last look, the agent first.
    members: Vec<Row>,
    /// The groups one of them led.
    groups: HashSet<u32>,
}

impl Family {
    fn of(agent: ProcessId) -> Self {
        let mut family = Self {
            members: Vec::new(),
            groups: HashSet::new(),
        };
        let (rows, steady) = look();
        family.grow(&HashSet::from([agent]), &rows, &steady);
        family
    }

    fn look(&mut self) {
        let known = self.members.iter().map(|row| row.id.clone()).collect();
        let (rows, steady) = look();
        self.grow(&known, &rows, &steady);
    }

    /// Finds the `known` ones in `rows`, and who else belongs to them in
    /// `steady`.
    fn grow(&mut self, known: &HashSet<ProcessId>, rows: &[Row], steady: &[Row]) {
        self.members = rows
            .iter()
            .filter(|row| known.contains(&row.id))
            .cloned()
            .collect();
        loop {
            // A group's ID isn't used again while someone is in it, so one a
            // member led stays theirs as long as a member is.
            self.groups = self
                .members
                .iter()
                .filter(|row| row.group == row.id.pid || self.groups.contains(&row.group))
                .map(|row| row.group)
                .collect();
            let pids: HashSet<u32> = self.members.iter().map(|row| row.id.pid).collect();
            let more: Vec<Row> = steady
                .iter()
                .filter(|row| {
                    !pids.contains(&row.id.pid)
                        && (pids.contains(&row.parent) || self.groups.contains(&row.group))
                })
                .cloned()
                .collect();
            if more.is_empty() {
                return;
            }
            self.members.extend(more);
        }
    }

    fn has(&self, process: &ProcessId) -> bool {
        self.members.iter().any(|row| row.id == *process)
    }

    fn holds(&self, pid: u32) -> bool {
        self.members.iter().any(|row| row.id.pid == pid)
    }

    fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    fn signal(&self, signal: Signal) {
        for row in &self.members {
            row.id.signal(signal);
        }
    }

    /// Looks until `done`, for at most `time`; whether it was.
    fn within(&mut self, time: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + time;
        while !done(self) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
            self.look();
        }
        true
    }
}

/// The processes that run, and those of them two looks in a row list alike.
/// Among the latter a parent's PID names the parent listed: one of the looks
/// at the child was between the two at its parent, which was the same process
/// all that time.
fn look() -> (Vec<Row>, Vec<Row>) {
    let first = rows();
    let second = rows();
    let steady = second
        .iter()
        .filter(|row| first.contains(row))
        .cloned()
        .collect();
    (second, steady)
}

/// Process `pid`; `None` when it ended, also while nobody has reaped it, or
/// can't be read.
#[cfg(target_os = "linux")]
fn row(pid: u32) -> Option<Row> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // After the name in parentheses, which can hold anything: the state, the
    // parent, the group, and as the 20th the start.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    if matches!(*fields.first()?, "Z" | "X" | "x") {
        return None;
    }
    let ticks: u64 = fields.get(19)?.parse().ok()?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = boot.trim();
    (!boot.is_empty()).then_some(())?;
    Some(Row {
        id: ProcessId {
            pid,
            started: format!("{boot} {ticks}"),
        },
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn rows() -> Vec<Row> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(row)
        .collect()
}

#[cfg(target_os = "macos")]
fn row(pid: u32) -> Option<Row> {
    let listed = crate::session::process_listing(pid)?;
    Some(Row {
        id: ProcessId {
            pid,
            started: listed.started,
        },
        parent: listed.parent,
        group: listed.group,
    })
}

#[cfg(target_os = "macos")]
fn rows() -> Vec<Row> {
    crate::session::process_ids()
        .into_iter()
        .filter_map(row)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn row(_pid: u32) -> Option<Row> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rows() -> Vec<Row> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use super::*;

    /// A shell that leads a group of its own, as agents do.
    fn agent(script: &str) -> (Child, ProcessId) {
        let child = Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap();
        let id = ProcessId::of(child.id()).unwrap();
        (child, id)
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let folder =
            std::env::temp_dir().join(format!("atur-orphan-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// The PIDs a script wrote, one a line.
    fn pids(file: &Path, count: usize) -> Vec<ProcessId> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = fs::read_to_string(file).unwrap_or_default();
            if text.lines().count() == count && text.ends_with('\n') {
                return text
                    .lines()
                    .map(|pid| ProcessId::of(pid.parse().unwrap()).unwrap())
                    .collect();
            }
            assert!(Instant::now() < deadline, "{text}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn write(folder: &Path, noted: &Noted) {
        fs::write(folder.join(FILE), serde_json::to_vec(noted).unwrap()).unwrap();
    }

    /// A server that ran once.
    fn gone() -> ProcessId {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let id = ProcessId::of(child.id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        id
    }

    #[test]
    fn only_an_agent_whose_server_is_gone_is_an_orphan() {
        let folder = folder("note");
        let (mut child, named) = agent("sleep 30");
        let left = || Orphan::left_in(&folder);
        fs::write(folder.join(FILE), b"{ not json").unwrap();
        assert_eq!(left(), None);
        // A build before the server was noted.
        fs::write(folder.join(FILE), serde_json::to_vec(&named).unwrap()).unwrap();
        assert_eq!(left(), None);
        // Its server runs: this is a copy of that server's folder.
        note(&folder, named.clone()).unwrap();
        assert_eq!(left(), None);
        forget_ended(&folder);
        assert!(folder.join(FILE).exists());
        // Another process that got the same PID.
        let other = ProcessId {
            started: format!("{}0", named.started),
            ..named.clone()
        };
        let server = gone();
        write(
            &folder,
            &Noted {
                agent: other.clone(),
                server: server.clone(),
            },
        );
        assert_eq!(left(), None);
        other.signal(Signal::KILL);
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none(), "it was signalled");

        write(
            &folder,
            &Noted {
                agent: named.clone(),
                server,
            },
        );
        assert_eq!(left(), Some(Orphan(named)));
        // One that ended counts as gone, reaped or not.
        assert!(left().unwrap().end());
        assert_eq!(left(), None);
        child.wait().unwrap();
        forget_ended(&folder);
        assert!(!folder.join(FILE).exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    /// What an agent that can't end its work leaves is ended, in process
    /// groups of its own and after their leaders exited; a process beside it
    /// is not.
    #[test]
    fn everything_that_comes_from_the_agent_ends_and_nothing_else() {
        let folder = folder("family");
        let file = folder.join("pids");
        let (mut beside, stranger) = agent("sleep 30");
        // A group with its leader, and one whose leader exits when asked and
        // leaves a member that ignores it.
        let script = |trap: &str| {
            format!(
                "trap {trap} TERM; set -m; sleep 31 & echo $! >> {0}; \
                 sh -c \"trap '' TERM; sh -c 'echo \\$\\$ >> {0}; while :; do sleep 0.1; done' & trap 'exit 0' TERM; while :; do sleep 0.1; done\" & echo $! >> {0}; \
                 while :; do sleep 0.1; done",
                file.display()
            )
        };
        for (trap, clean) in [("''", false), ("'exit 143'", true)] {
            let _ = fs::remove_file(&file);
            let (mut child, named) = agent(&script(trap));
            let work = pids(&file, 3);
            assert_eq!(Orphan(named).end(), clean);
            for process in &work {
                assert!(!process.runs(), "{process:?} of {work:?} was left");
            }
            assert!(stranger.runs());
            child.wait().unwrap();
        }
        beside.kill().unwrap();
        beside.wait().unwrap();
        fs::remove_dir_all(&folder).unwrap();
    }

    /// An agent that started this very server, such as by restarting the
    /// app, isn't stopped with it.
    #[test]
    fn a_server_that_runs_in_the_agent_leaves_it_alone() {
        let parent = row(std::process::id()).unwrap().parent;
        let family = Family::of(ProcessId::of(parent).unwrap());
        assert!(family.holds(std::process::id()));
    }
}
