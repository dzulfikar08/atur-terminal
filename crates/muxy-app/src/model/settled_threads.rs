//! Which threads the user settled or brought back in the Threads sidebar,
//! kept in `settled-threads.json` next to the app's state file.
//!
//! A mark remembers the thread's last activity at the time of the choice, so
//! it ends by itself once the thread moves on (a new turn): the thread is then
//! sorted by its state again. Idle threads untouched for [`AUTO_SETTLE_MS`]
//! count as settled without a mark; "Unsettle" on one of those is a mark too.

use std::collections::HashMap;
use std::path::Path;

use muxy_app_core::ServerId;
use muxy_protocol::AgentState;
use serde_json::{Value, json};

/// How long an idle thread rests before it counts as settled.
pub(crate) const AUTO_SETTLE_MS: u64 = 3 * 24 * 60 * 60 * 1000;
const VERSION: u64 = 1;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// What the user chose for one thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Mark {
    /// The thread's last activity when the choice was made.
    pub(crate) updated: u64,
    pub(crate) settled: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Marks {
    marks: HashMap<(ServerId, u64), Mark>,
}

impl Marks {
    pub(crate) fn load(path: &Path) -> Self {
        let Some(value) = read(path) else {
            return Self::default();
        };
        Self::from_json(&value)
    }

    fn from_json(value: &Value) -> Self {
        let mut marks = HashMap::new();
        if value["version"].as_u64() != Some(VERSION) {
            return Self::default();
        }
        for entry in value["threads"].as_array().into_iter().flatten() {
            let (Some(server), Some(session), Some(updated), Some(settled)) = (
                entry["server"].as_str().and_then(|id| id.parse().ok()),
                entry["session"].as_u64(),
                entry["updated"].as_u64(),
                entry["settled"].as_bool(),
            ) else {
                continue;
            };
            marks.insert((server, session), Mark { updated, settled });
        }
        Self { marks }
    }

    fn to_json(&self) -> Value {
        let mut threads: Vec<_> = self.marks.iter().collect();
        threads.sort_by_key(|((server, session), _)| (server.to_string(), *session));
        json!({
            "version": VERSION,
            "threads": threads.into_iter().map(|((server, session), mark)| json!({
                "server": server.to_string(),
                "session": session,
                "updated": mark.updated,
                "settled": mark.settled,
            })).collect::<Vec<_>>(),
        })
    }

    pub(crate) fn serialized(&self) -> Vec<u8> {
        serde_json::to_vec(&self.to_json()).unwrap_or_default()
    }

    /// Records the choice for a thread whose last activity is `updated`.
    pub(crate) fn set(&mut self, server: ServerId, session: u64, updated: u64, settled: bool) {
        self.marks
            .insert((server, session), Mark { updated, settled });
    }

    pub(crate) fn get(&self, server: ServerId, session: u64) -> Option<Mark> {
        self.marks.get(&(server, session)).copied()
    }

    /// Drops the marks of `server`'s threads that are gone from `listed`
    /// (session, last activity) or have moved on since; they decide nothing.
    /// Returns whether any went.
    pub(crate) fn prune(&mut self, server: ServerId, listed: &HashMap<u64, u64>) -> bool {
        let before = self.marks.len();
        self.marks.retain(|(owner, session), mark| {
            *owner != server || listed.get(session).is_some_and(|at| *at <= mark.updated)
        });
        self.marks.len() != before
    }
}

/// Whether a thread is settled: by its mark while the thread has not moved
/// past it, else by resting. Working threads never are.
pub(crate) fn settled(mark: Option<Mark>, state: AgentState, updated: u64, now: u64) -> bool {
    if state == AgentState::Working {
        return false;
    }
    if let Some(mark) = mark.filter(|mark| updated <= mark.updated) {
        return mark.settled;
    }
    matches!(state, AgentState::Idle | AgentState::Unknown)
        && now.saturating_sub(updated) > AUTO_SETTLE_MS
}

fn read(path: &Path) -> Option<Value> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Writes `bytes` through a temporary file, so a crash leaves the old file.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = std::path::PathBuf::from(temporary);
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // Private, as the app's other state files are.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        // The rename itself survives a crash only once the folder is synced.
        std::fs::File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 100 * DAY;

    #[test]
    fn idle_threads_settle_after_three_days_but_others_do_not() {
        let old = NOW - 3 * DAY - 1;
        assert!(settled(None, AgentState::Idle, old, NOW));
        assert!(!settled(None, AgentState::Idle, NOW - 3 * DAY, NOW));
        assert!(!settled(None, AgentState::Done, old, NOW));
        assert!(!settled(None, AgentState::Blocked, old, NOW));
        assert!(!settled(None, AgentState::Working, old, NOW));
    }

    #[test]
    fn a_mark_holds_until_the_thread_moves_on() {
        let at = NOW - DAY;
        let settle = Some(Mark {
            updated: at,
            settled: true,
        });
        assert!(settled(settle, AgentState::Done, at, NOW));
        assert!(!settled(settle, AgentState::Done, at + 1, NOW));
        let unsettle = Some(Mark {
            updated: NOW - 5 * DAY,
            settled: false,
        });
        assert!(!settled(unsettle, AgentState::Idle, NOW - 5 * DAY, NOW));
        assert!(settled(unsettle, AgentState::Idle, NOW - 4 * DAY, NOW));
    }

    #[test]
    fn a_working_thread_is_never_settled_even_when_marked() {
        let mark = Some(Mark {
            updated: 5,
            settled: true,
        });
        assert!(!settled(mark, AgentState::Working, 5, NOW));
    }

    #[test]
    fn marks_survive_a_restart_and_stale_ones_are_pruned() {
        let server = ServerId::local();
        let mut marks = Marks::default();
        marks.set(server, 1, 10, true);
        marks.set(server, 2, 10, true);
        marks.set(server, 3, 10, false);
        let directory = std::env::temp_dir().join(format!("settled-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("settled-threads.json");
        write(&path, &marks.serialized()).unwrap();
        let mut loaded = Marks::load(&path);
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(
            loaded.get(server, 1),
            Some(Mark {
                updated: 10,
                settled: true
            })
        );
        // 1 unchanged, 2 moved on, 3 gone from the listing.
        let listed = HashMap::from([(1, 10), (2, 11)]);
        assert!(loaded.prune(server, &listed));
        assert!(loaded.get(server, 1).is_some());
        assert!(loaded.get(server, 2).is_none());
        assert!(loaded.get(server, 3).is_none());
    }

    #[test]
    fn a_damaged_or_newer_file_is_ignored() {
        assert!(
            Marks::from_json(&json!({"version": 9, "threads": []}))
                .marks
                .is_empty()
        );
        assert!(Marks::from_json(&json!("x")).marks.is_empty());
    }
}
