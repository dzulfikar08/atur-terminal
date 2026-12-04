//! Finds the agent session a terminal's Claude Code or Codex works in, from
//! the session files the agent writes, so a thread can resume it.
//!
//! A session the agent was started to resume (`claude --resume <id>`, `codex
//! resume <id>`) is taken as it is. Otherwise neither agent says which of
//! its sessions a process runs, so the session files of the terminal's
//! folder are looked at: those a thread owns are skipped, and of the rest,
//! the one written since the agent started. When two fit (another agent of
//! the same kind works in the same folder), nothing is guessed. Where the
//! agent's start is unknown (no `/proc`, as on macOS), the newest one is
//! taken.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use muxy_protocol::{AgentProvider, is_agent_argument};

use super::process::AgentProcess;

/// How many of Codex's newest day folders are looked at.
const CODEX_DAYS: usize = 7;
/// The most of Codex's session files read in one lookup.
const CODEX_CANDIDATES: usize = 256;
/// Codex's first line holds its instructions; longer ones are skipped.
const CODEX_FIRST_LINE: u64 = 4 * 1024 * 1024;

/// Where an agent keeps its config and sessions.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentHome {
    /// `CLAUDE_CONFIG_DIR` (or `CODEX_HOME`) unset. Not the same as naming
    /// `~/.claude`: unset, Claude Code reads its global config from
    /// `~/.claude.json`; set, from `.claude.json` in that folder.
    Default,
    /// The folder the variable names.
    Folder(PathBuf),
}

impl AgentHome {
    /// From the variable's value, unset or empty being the default.
    pub(crate) fn from_var(value: Option<&str>) -> Self {
        value
            .filter(|value| !value.is_empty())
            .map_or(Self::Default, |value| Self::Folder(PathBuf::from(value)))
    }

    /// What the server's own environment gives an agent it starts.
    pub(crate) fn of_server(variable: &str) -> Self {
        Self::from_var(std::env::var(variable).ok().as_deref())
    }

    /// The folder sessions are in: the named one, or `default` in the
    /// user's home.
    fn folder(&self, home: Option<&Path>, default: &str) -> Option<PathBuf> {
        match self {
            Self::Folder(folder) => Some(folder.clone()),
            Self::Default => home.map(|home| home.join(default)),
        }
    }
}

/// A Claude Code config folder sessions are looked for in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaudePlace {
    /// Claude Code, or Z.ai for its own folder.
    pub(crate) provider: AgentProvider,
    pub(crate) home: AgentHome,
    /// Where its `projects/` are.
    pub(crate) folder: PathBuf,
}

/// Where agents keep their sessions.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Places {
    pub(crate) claude: Vec<ClaudePlace>,
    /// Codex's home, and the folder its `sessions/` are in.
    pub(crate) codex: Option<(AgentHome, PathBuf)>,
}

impl Places {
    /// What the server's own environment names, the default folders, and
    /// the Claude config folder of Z.ai threads: the fallback when the
    /// agent's environment can't be read.
    pub(crate) fn of_server(zai_config: &Path) -> Self {
        let user = std::env::home_dir();
        let mut claude: Vec<ClaudePlace> = [
            AgentHome::of_server("CLAUDE_CONFIG_DIR"),
            AgentHome::Default,
        ]
        .into_iter()
        .filter_map(|home| {
            Some(ClaudePlace {
                provider: AgentProvider::Claude,
                folder: home.folder(user.as_deref(), ".claude")?,
                home,
            })
        })
        .collect();
        claude.push(ClaudePlace {
            provider: AgentProvider::Zai,
            home: AgentHome::Folder(zai_config.to_path_buf()),
            folder: zai_config.to_path_buf(),
        });
        claude.dedup_by(|a, b| a.folder == b.folder);
        let codex = AgentHome::of_server("CODEX_HOME");
        Self {
            claude,
            codex: codex
                .folder(user.as_deref(), ".codex")
                .map(|folder| (codex, folder)),
        }
    }

    /// The folders the terminal's agent uses, from its own environment.
    pub(crate) fn of_process(process: &AgentProcess, zai_config: &Path) -> Self {
        let user = process.var("HOME").map(PathBuf::from);
        let home = AgentHome::from_var(process.var("CLAUDE_CONFIG_DIR"));
        let claude = home
            .folder(user.as_deref(), ".claude")
            .map(|folder| ClaudePlace {
                provider: if folder == zai_config {
                    AgentProvider::Zai
                } else {
                    AgentProvider::Claude
                },
                home,
                folder,
            })
            .into_iter()
            .collect();
        let codex = AgentHome::from_var(process.var("CODEX_HOME"));
        Self {
            claude,
            codex: codex
                .folder(user.as_deref(), ".codex")
                .map(|folder| (codex, folder)),
        }
    }
}

/// An agent session a thread can resume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Found {
    pub(crate) provider: AgentProvider,
    pub(crate) session: String,
    /// Where the session lives, which the thread's agent must use too.
    pub(crate) home: AgentHome,
}

/// What to look for.
pub(crate) struct Lookup<'a> {
    pub(crate) provider: AgentProvider,
    pub(crate) cwd: &'a Path,
    /// When the terminal's agent started, if known.
    pub(crate) since: Option<SystemTime>,
    /// The session the agent was started to resume.
    pub(crate) resumed: Option<String>,
    /// Whether a thread owns a session ID.
    pub(crate) owned: &'a dyn Fn(&str) -> bool,
}

/// Why no session was found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Missing {
    NotFound,
    /// The session belongs to a thread already.
    Owned(String),
    /// This many sessions fit.
    Ambiguous(usize),
}

/// One session file that may be the agent's.
struct Candidate {
    modified: SystemTime,
    provider: AgentProvider,
    session: String,
    home: AgentHome,
}

/// The session of `lookup.provider` (Claude Code or Codex) for its folder.
pub(crate) fn find(places: &Places, lookup: &Lookup<'_>) -> Result<Found, Missing> {
    let candidates = match lookup.provider {
        AgentProvider::Claude | AgentProvider::Zai => claude(places, lookup.cwd),
        AgentProvider::Codex => places
            .codex
            .as_ref()
            .map(|(home, folder)| codex(home, folder, lookup.cwd, lookup.since))
            .unwrap_or_default(),
        _ => return Err(Missing::NotFound),
    };
    // A session named on the agent's command line, when it is one: a
    // session file of the folder, or an ID as both agents make them. An
    // option's value read as the ID (`--add-dir ../x`) is neither.
    if let Some(resumed) = &lookup.resumed {
        let known = candidates.iter().find(|c| &c.session == resumed);
        if known.is_some() || looks_like_uuid(resumed) {
            if (lookup.owned)(resumed) {
                return Err(Missing::Owned(resumed.clone()));
            }
            // A session file not seen is in the agent's own folder.
            let (provider, home) = match (known, lookup.provider) {
                (Some(known), _) => (known.provider, known.home.clone()),
                (None, AgentProvider::Codex) => (
                    AgentProvider::Codex,
                    places.codex.clone().ok_or(Missing::NotFound)?.0,
                ),
                (None, _) => places
                    .claude
                    .first()
                    .map(|place| (place.provider, place.home.clone()))
                    .ok_or(Missing::NotFound)?,
            };
            return Ok(Found {
                provider,
                session: resumed.clone(),
                home,
            });
        }
    }
    let mut fitting: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| !(lookup.owned)(&candidate.session))
        .filter(|candidate| lookup.since.is_none_or(|since| candidate.modified >= since))
        .collect();
    if lookup.since.is_none() {
        // Unknown start: the newest is the likeliest.
        fitting.sort_by(|a, b| b.modified.cmp(&a.modified));
        fitting.truncate(1);
    }
    match fitting.len() {
        0 => Err(Missing::NotFound),
        1 => {
            let found = fitting.remove(0);
            Ok(Found {
                provider: found.provider,
                session: found.session,
                home: found.home,
            })
        }
        many => Err(Missing::Ambiguous(many)),
    }
}

/// `8-4-4-4-12` hex digits, as Claude Code's and Codex's session IDs are.
fn looks_like_uuid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Claude Code's folder name for a working folder: every character but an
/// ASCII letter or digit becomes `-` (`/home/a/.x` is `-home-a--x`).
pub(crate) fn claude_project(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Every `<config>/projects/<cwd>/<session>.jsonl`.
fn claude(places: &Places, cwd: &Path) -> Vec<Candidate> {
    let project = claude_project(cwd);
    let mut found = Vec::new();
    for place in &places.claude {
        let Ok(entries) = fs::read_dir(place.folder.join("projects").join(&project)) else {
            continue;
        };
        found.extend(entries.filter_map(Result::ok).filter_map(|entry| {
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "jsonl")
            {
                return None;
            }
            let session = path.file_stem()?.to_str()?.to_owned();
            // Older builds kept subagents beside their sessions.
            if session.starts_with("agent-") || !is_agent_argument(&session) {
                return None;
            }
            Some(Candidate {
                modified: entry.metadata().ok()?.modified().ok()?,
                provider: place.provider,
                session,
                home: place.home.clone(),
            })
        }));
    }
    found
}

/// Codex's sessions of `cwd` in its newest day folders
/// (`sessions/YYYY/MM/DD/rollout-….jsonl`), those written since `since`.
fn codex(home: &AgentHome, folder: &Path, cwd: &Path, since: Option<SystemTime>) -> Vec<Candidate> {
    let mut files = Vec::new();
    for day in newest_days(&folder.join("sessions"), CODEX_DAYS) {
        let Ok(entries) = fs::read_dir(day) else {
            continue;
        };
        files.extend(entries.filter_map(Result::ok).filter_map(|entry| {
            let path = entry.path();
            let rollout = entry.file_name().to_string_lossy().starts_with("rollout-")
                && path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl");
            let modified = entry.metadata().ok()?.modified().ok()?;
            (rollout && since.is_none_or(|since| modified >= since)).then_some((modified, path))
        }));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .take(CODEX_CANDIDATES)
        .filter_map(|(modified, path)| {
            Some(Candidate {
                modified,
                provider: AgentProvider::Codex,
                session: codex_session(&path, cwd)?,
                home: home.clone(),
            })
        })
        .collect()
}

/// The `count` newest `YYYY/MM/DD` folders under `root`, newest first.
fn newest_days(root: &Path, count: usize) -> Vec<PathBuf> {
    let sorted = |dir: &Path| -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort_by(|a, b| b.cmp(a));
        dirs
    };
    let mut days = Vec::new();
    for year in sorted(root) {
        for month in sorted(&year) {
            for day in sorted(&month) {
                if days.len() == count {
                    return days;
                }
                days.push(day);
            }
        }
    }
    days
}

/// The session ID of a rollout whose first line is the `session_meta` of
/// `cwd`.
fn codex_session(path: &Path, cwd: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(CODEX_FIRST_LINE))
        .read_until(b'\n', &mut line)
        .ok()?;
    let record: serde_json::Value = serde_json::from_slice(&line).ok()?;
    if record.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = record.get("payload")?;
    if Path::new(payload.get("cwd")?.as_str()?) != cwd {
        return None;
    }
    let id = payload.get("id")?.as_str()?;
    is_agent_argument(id).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("atur-discover-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str, age: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        let when = SystemTime::now() - Duration::from_secs(age);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn ago(seconds: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(seconds)
    }

    fn lookup<'a>(
        provider: AgentProvider,
        cwd: &'a Path,
        owned: &'a dyn Fn(&str) -> bool,
    ) -> Lookup<'a> {
        Lookup {
            provider,
            cwd,
            since: None,
            resumed: None,
            owned,
        }
    }

    fn session(result: Result<Found, Missing>) -> Result<(AgentProvider, String), Missing> {
        result.map(|found| (found.provider, found.session))
    }

    #[test]
    fn claude_names_folders_as_it_does_on_disk() {
        assert_eq!(
            claude_project(Path::new("/home/dzul/.t3/scratch_2 x")),
            "-home-dzul--t3-scratch-2-x"
        );
        assert_eq!(
            claude_project(Path::new("/home/dzul/Documents/JoyoDigitama/atur")),
            "-home-dzul-Documents-JoyoDigitama-atur"
        );
    }

    /// The user's shell names a config folder the server doesn't know; the
    /// agent's own environment finds its session there, and the thread is
    /// told to use that folder.
    #[test]
    fn the_agents_own_config_folder_is_searched() {
        let root = temp("config");
        let cwd = Path::new("/work/my.app");
        let (server, hub, zai) = (
            root.join("claude"),
            root.join("claude-hub"),
            root.join("zai"),
        );
        let project = |config: &Path| config.join("projects").join("-work-my-app");
        // A month-old session where the server would look.
        write(&project(&server).join("0199-old.jsonl"), "{}", 30 * 86_400);
        write(&project(&hub).join("0199-hub.jsonl"), "{}", 5);
        let none = |_: &str| false;
        let mut process = AgentProcess::default();
        process.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            hub.to_string_lossy().into_owned(),
        );
        let places = Places::of_process(&process, &zai);
        let mut wanted = lookup(AgentProvider::Claude, cwd, &none);
        wanted.since = Some(ago(60));
        let found = find(&places, &wanted).unwrap();
        assert_eq!(found.session, "0199-hub");
        assert_eq!(found.home, AgentHome::Folder(hub));

        // Z.ai's folder makes a Z.ai thread.
        write(&project(&zai).join("0199-zai.jsonl"), "{}", 5);
        process.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            zai.to_string_lossy().into_owned(),
        );
        let found = find(&Places::of_process(&process, &zai), &wanted).unwrap();
        assert_eq!(
            (found.provider, found.home),
            (AgentProvider::Zai, AgentHome::Folder(zai.clone()))
        );

        // No variable: the sessions are in `~/.claude` of the agent's home,
        // and the thread is told to leave the variable unset, not to name
        // that folder.
        let user = root.join("home");
        write(
            &project(&user.join(".claude")).join("0199-default.jsonl"),
            "{}",
            5,
        );
        process.env.remove("CLAUDE_CONFIG_DIR");
        process
            .env
            .insert("HOME".into(), user.to_string_lossy().into_owned());
        let found = find(&Places::of_process(&process, &zai), &wanted).unwrap();
        assert_eq!(
            (found.session.as_str(), found.home),
            ("0199-default", AgentHome::Default)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn threads_sessions_and_old_ones_are_skipped_and_two_fitting_are_refused() {
        let root = temp("claude");
        let cwd = Path::new("/work");
        let config = root.join("claude");
        let project = config.join("projects").join("-work");
        write(&project.join("0199-old.jsonl"), "{}", 3600);
        write(&project.join("0199-thread.jsonl"), "{}", 1);
        write(&project.join("0199-mine.jsonl"), "{}", 10);
        write(&project.join("agent-1234.jsonl"), "{}", 0);
        write(&project.join("notes.txt"), "", 0);
        let places = Places {
            claude: vec![ClaudePlace {
                provider: AgentProvider::Claude,
                home: AgentHome::Folder(config.clone()),
                folder: config.clone(),
            }],
            codex: None,
        };
        let owned = |id: &str| id == "0199-thread";
        let mut wanted = lookup(AgentProvider::Claude, cwd, &owned);
        wanted.since = Some(ago(60));
        assert_eq!(
            session(find(&places, &wanted)),
            Ok((AgentProvider::Claude, "0199-mine".to_owned()))
        );
        // Unknown start: the newest a thread doesn't own.
        wanted.since = None;
        assert_eq!(
            session(find(&places, &wanted)),
            Ok((AgentProvider::Claude, "0199-mine".to_owned()))
        );
        // Another Claude Code in the same folder since then: no guessing.
        write(&project.join("0199-other.jsonl"), "{}", 2);
        wanted.since = Some(ago(60));
        assert_eq!(find(&places, &wanted), Err(Missing::Ambiguous(2)));
        // An option's value read as the ID is no session: still refused.
        wanted.resumed = Some("../shared".to_owned());
        assert_eq!(find(&places, &wanted), Err(Missing::Ambiguous(2)));
        // An ID as agents make them is taken, also without its file here.
        let uuid = "0199a2b4-ed76-7c3e-9d1f-2b4c6d8e0a12";
        wanted.resumed = Some(uuid.to_owned());
        assert_eq!(
            session(find(&places, &wanted)),
            Ok((AgentProvider::Claude, uuid.to_owned()))
        );
        // Unless the agent says which one it resumed.
        wanted.resumed = Some("0199-old".to_owned());
        assert_eq!(
            session(find(&places, &wanted)),
            Ok((AgentProvider::Claude, "0199-old".to_owned()))
        );
        wanted.resumed = Some("0199-thread".to_owned());
        assert_eq!(
            find(&places, &wanted),
            Err(Missing::Owned("0199-thread".to_owned()))
        );
        wanted.resumed = None;
        wanted.since = Some(ago(0) + Duration::from_secs(60));
        assert_eq!(find(&places, &wanted), Err(Missing::NotFound));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn codex_sessions_of_the_folder_are_found_in_recent_days() {
        let home = temp("codex");
        let meta = |id: &str, cwd: &str| {
            format!(
                "{{\"timestamp\":\"t\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"base_instructions\":{{\"text\":\"…\"}}}}}}\n{{\"type\":\"event_msg\"}}\n"
            )
        };
        let day = |date: &str| home.join("sessions").join(date);
        write(
            &day("2026/11/30").join("rollout-a.jsonl"),
            &meta("019a-old", "/work"),
            300,
        );
        write(
            &day("2026/12/01").join("rollout-c.jsonl"),
            &meta("019a-elsewhere", "/other"),
            0,
        );
        write(&day("2026/12/01").join("rollout-d.jsonl"), "not json\n", 0);
        write(
            &day("2026/12/01").join("rollout-e.jsonl"),
            &meta("--yolo", "/work"),
            0,
        );
        write(
            &day("2026/12/01").join("rollout-f.jsonl"),
            &meta("019a-new", "/work"),
            5,
        );
        for date in [
            "2026/11/25",
            "2026/11/26",
            "2026/11/27",
            "2026/11/28",
            "2026/11/29",
        ] {
            write(
                &day(date).join("rollout-x.jsonl"),
                &meta("019a-x", "/other"),
                0,
            );
        }
        // Older than the seven newest days, so not read though just written.
        write(
            &day("2026/11/01").join("rollout-z.jsonl"),
            &meta("019a-ancient", "/work"),
            0,
        );
        let places = Places {
            claude: Vec::new(),
            codex: Some((AgentHome::Default, home.clone())),
        };
        let none = |_: &str| false;
        let mut wanted = lookup(AgentProvider::Codex, Path::new("/work"), &none);
        wanted.since = Some(ago(60));
        assert_eq!(
            session(find(&places, &wanted)),
            Ok((AgentProvider::Codex, "019a-new".to_owned()))
        );
        let elsewhere = lookup(AgentProvider::Codex, Path::new("/nowhere"), &none);
        assert_eq!(find(&places, &elsewhere), Err(Missing::NotFound));
        let antigravity = lookup(AgentProvider::Antigravity, Path::new("/work"), &none);
        assert_eq!(find(&places, &antigravity), Err(Missing::NotFound));
        let _ = fs::remove_dir_all(home);
    }
}
