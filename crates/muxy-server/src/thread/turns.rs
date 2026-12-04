//! What a thread keeps about each of its turns, so the user can edit a
//! prompt, restore the files from before it, or fork from its reply:
//! `<thread>/turns.json`.
//!
//! A turn is named by the record number of the prompt that began it. For each
//! the server remembers where the agent's conversation stood just before it
//! (the agent's own name for the end of the turn before) and the end of the
//! turn itself, and the copy of the folder made before it
//! ([`crate::git::checkpoint`]). The names are the agent's own and only mean
//! something to it; they are checked like session IDs before they reach a
//! command line.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

const FILE: &str = "turns.json";

/// Where the agent's conversation stood just before a turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "token", rename_all = "snake_case")]
pub(crate) enum Before {
    /// Nothing yet: going back here starts the agent's session over.
    Start,
    /// At the end of the turn the agent names so.
    At(String),
    /// Not known: the turn before did not end cleanly, someone else (a
    /// terminal) added to the session, or the conversation came from
    /// elsewhere. The turn can't be rewound to.
    Unknown,
}

/// One turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Mark {
    /// The record number of the prompt that began the turn.
    pub(crate) prompt: u64,
    /// Numbers the turn's copy of the folder; never reused in a thread, so a
    /// rewound turn's copy is not overwritten by the turn that replaces it.
    pub(crate) number: u64,
    pub(crate) before: Before,
    /// The reference of the copy of the folder made before the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) snapshot: Option<String>,
    /// The agent's name for the end of the turn, once it ended cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Turns {
    pub(crate) marks: Vec<Mark>,
    /// The number the next copy of the folder gets.
    #[serde(default)]
    pub(crate) next: u64,
    /// The conversation may have changed without the thread's turns: a
    /// terminal had it. The next turn's start is not known.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) gap: bool,
    /// The agent named the end of the turn that is about to finish.
    #[serde(skip)]
    pub(crate) pending_end: Option<String>,
    /// Saving the folder took too long: not tried again until the server
    /// starts again.
    #[serde(skip)]
    pub(crate) too_slow: bool,
}

impl Turns {
    pub(crate) fn load(folder: &Path) -> Self {
        match fs::read(folder.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                log::error!("{}: {error}", folder.join(FILE).display());
                Self::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                log::error!("{}: {error}", folder.join(FILE).display());
                Self::default()
            }
        }
    }

    pub(crate) fn save(&self, folder: &Path) -> io::Result<()> {
        let temporary = folder.join("turns.json.tmp");
        let mut file = fs::File::create(&temporary)?;
        io::Write::write_all(&mut file, &serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::rename(temporary, folder.join(FILE))?;
        fs::File::open(folder)?.sync_all()
    }

    /// Whether the thread ever made a copy of its folder.
    pub(crate) fn exists(folder: &Path) -> bool {
        folder.join(FILE).is_file()
    }

    /// Where the conversation stands before a turn that starts now: at the
    /// end of the latest turn when it ended cleanly; at the start when there
    /// is no turn and the agent has no session; else not known. `session` is
    /// whether the agent has a session already.
    pub(crate) fn before_next(&self, session: bool) -> Before {
        if self.gap {
            return Before::Unknown;
        }
        match self.marks.last() {
            Some(mark) => mark.end.clone().map_or(Before::Unknown, Before::At),
            None if session => Before::Unknown,
            None => Before::Start,
        }
    }

    pub(crate) fn find(&self, prompt: u64) -> Option<&Mark> {
        self.marks.iter().find(|mark| mark.prompt == prompt)
    }

    /// The turn that holds record `seq`: the latest that began at or before it.
    pub(crate) fn holding(&self, seq: u64) -> Option<&Mark> {
        self.marks.iter().rev().find(|mark| mark.prompt <= seq)
    }

    /// Forgets the turns from `prompt` on, as a rewind does. Their copies of
    /// the folder stay in the repository until the thread is deleted.
    pub(crate) fn rewind_to(&mut self, prompt: u64) {
        self.marks.retain(|mark| mark.prompt < prompt);
        self.pending_end = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(prompt: u64, end: Option<&str>) -> Mark {
        Mark {
            prompt,
            number: prompt,
            before: Before::Unknown,
            snapshot: None,
            end: end.map(str::to_owned),
        }
    }

    #[test]
    fn a_turn_can_be_rewound_to_only_when_the_one_before_ended_cleanly() {
        let mut turns = Turns::default();
        // A thread with no turns and no session starts from nothing; one
        // that already has a session (imported) has history Atur doesn't
        // know.
        assert_eq!(turns.before_next(false), Before::Start);
        assert_eq!(turns.before_next(true), Before::Unknown);
        turns.marks.push(mark(1, Some("uuid-1")));
        assert_eq!(turns.before_next(true), Before::At("uuid-1".to_owned()));
        turns.marks.push(mark(5, None));
        assert_eq!(turns.before_next(true), Before::Unknown);
        // A terminal that had the conversation may have added to it.
        turns.marks.push(mark(9, Some("uuid-9")));
        turns.gap = true;
        assert_eq!(turns.before_next(true), Before::Unknown);
    }

    #[test]
    fn a_reply_belongs_to_the_turn_that_began_before_it() {
        let mut turns = Turns::default();
        turns
            .marks
            .extend([mark(1, None), mark(10, None), mark(20, None)]);
        assert_eq!(turns.holding(1).map(|m| m.prompt), Some(1));
        assert_eq!(turns.holding(19).map(|m| m.prompt), Some(10));
        assert_eq!(turns.holding(99).map(|m| m.prompt), Some(20));
        assert!(turns.holding(0).is_none());
        turns.rewind_to(10);
        assert_eq!(turns.marks.len(), 1);
    }

    #[test]
    fn turns_survive_a_restart_and_a_damaged_file_starts_over() -> io::Result<()> {
        let folder = std::env::temp_dir().join(format!(
            "atur-turns-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&folder)?;
        let mut turns = Turns::default();
        turns.marks.push(Mark {
            snapshot: Some("refs/atur/threads/1/0".to_owned()),
            before: Before::At("uuid-0".to_owned()),
            ..mark(3, Some("uuid-3"))
        });
        turns.next = 1;
        turns.save(&folder)?;
        let loaded = Turns::load(&folder);
        assert_eq!(loaded.marks, turns.marks);
        assert_eq!(loaded.next, 1);
        fs::write(folder.join(FILE), b"{ not json")?;
        assert!(Turns::load(&folder).marks.is_empty());
        fs::remove_dir_all(&folder)
    }
}
