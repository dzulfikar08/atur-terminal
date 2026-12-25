//! T3 Code's conversations, read from its database without ever writing to
//! it, so a thread can continue one: the agent session it ran, the folder it
//! ran in, and its earlier messages from the agent's own session file.

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use muxy_protocol::{
    AgentProvider, ItemText, PromptEvent, ThreadEvent, TurnFinishedEvent, TurnOutcome,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

/// Points at another T3 Code database, for tests and unusual installs.
const DATABASE_VARIABLE: &str = "ATUR_T3_STATE";

/// The most earlier turns an imported thread shows.
pub(crate) const MAX_HISTORY_TURNS: usize = 200;

/// One T3 Code conversation a thread can continue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Conversation {
    /// T3 Code's thread ID.
    pub(crate) source: String,
    pub(crate) title: String,
    /// T3 Code's name for the project.
    pub(crate) project: String,
    /// Its worktree, if it had one.
    pub(crate) worktree: Option<PathBuf>,
    /// The project's folder.
    pub(crate) root: PathBuf,
    pub(crate) agent: AgentProvider,
    /// Milliseconds since 1970.
    pub(crate) updated: u64,
    /// The agent's own session ID: Claude Code's session, Codex's thread.
    pub(crate) native: String,
    /// T3 Code still runs the agent session.
    pub(crate) running: bool,
    pub(crate) archived: bool,
    /// T3 Code's provider instance, which names the agent's config folder.
    pub(crate) instance: Option<String>,
}

impl Conversation {
    /// Where it ran: its worktree while that exists, else the project.
    pub(crate) fn directory(&self) -> PathBuf {
        self.worktree
            .clone()
            .filter(|worktree| worktree.is_dir())
            .unwrap_or_else(|| self.root.clone())
    }
}

/// T3 Code's database on this computer, if it has one.
pub(crate) fn database() -> Option<PathBuf> {
    let path = std::env::var_os(DATABASE_VARIABLE)
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/userdata/statev2.sqlite")))?;
    path.is_file().then_some(path)
}

/// Opens the database read-only: `SQLite` never writes to the database. With
/// T3 Code closed, it may create the `-wal` and `-shm` files beside it.
pub(super) fn open(database: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(connection)
}

/// Its conversations that ran Claude Code or Codex, newest first, skipping
/// deleted ones and ones whose agent session isn't known yet.
const CONVERSATIONS: &str = "
    SELECT t.thread_id,
           t.title,
           COALESCE(p.title, ''),
           json_extract(t.payload_json, '$.worktreePath'),
           COALESCE(p.workspace_root, ''),
           CAST((julianday(t.updated_at) - 2440587.5) * 86400000 AS INTEGER),
           json_extract(pt.payload_json, '$.driver'),
           json_extract(pt.payload_json, '$.nativeThreadRef.nativeId'),
           json_extract(pt.payload_json, '$.status'),
           t.archived_at,
           json_extract(pt.payload_json, '$.providerInstanceId')
      FROM orchestration_v2_projection_threads t
      JOIN orchestration_v2_projection_provider_threads pt
        ON pt.provider_thread_id = t.active_provider_thread_id
      LEFT JOIN projection_projects p ON p.project_id = t.project_id
     WHERE t.deleted_at IS NULL
       AND json_extract(pt.payload_json, '$.driver') IN ('claudeAgent', 'codex')
       AND json_extract(pt.payload_json, '$.nativeThreadRef.nativeId') IS NOT NULL
       AND COALESCE(json_extract(t.payload_json, '$.lineage.relationshipToParent'), '')
           <> 'subagent'
       AND COALESCE(json_extract(t.payload_json, '$.lineage.sideChat'), 0) = 0";

fn conversation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Conversation>> {
    let driver: String = row.get(6)?;
    let agent = match driver.as_str() {
        "claudeAgent" => AgentProvider::Claude,
        "codex" => AgentProvider::Codex,
        _ => return Ok(None),
    };
    let root: String = row.get(4)?;
    let native: String = row.get(7)?;
    let source: String = row.get(0)?;
    if root.is_empty()
        || !muxy_protocol::is_agent_argument(&native)
        || source.is_empty()
        || source.len() > muxy_protocol::MAX_AGENT_NAME
    {
        return Ok(None);
    }
    Ok(Some(Conversation {
        source,
        title: row.get(1)?,
        project: row.get(2)?,
        worktree: row
            .get::<_, Option<String>>(3)?
            .filter(|path| !path.is_empty())
            .map(PathBuf::from),
        root: PathBuf::from(root),
        agent,
        updated: row
            .get::<_, Option<i64>>(5)?
            .and_then(|millis| u64::try_from(millis).ok())
            .unwrap_or(0),
        native,
        running: row.get::<_, Option<String>>(8)?.as_deref() == Some("active"),
        archived: row.get::<_, Option<String>>(9)?.is_some(),
        instance: row.get(10)?,
    }))
}

/// The Claude Code config folder T3 Code gives `instance` in its settings
/// (`providerInstances.<id>.config.homePath`), beside its database.
pub(crate) fn instance_home(database: &Path, instance: &str) -> Option<PathBuf> {
    let settings = fs::read(database.with_file_name("settings.json")).ok()?;
    let settings: serde_json::Value = serde_json::from_slice(&settings).ok()?;
    settings["providerInstances"][instance]["config"]["homePath"]
        .as_str()
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
}

/// One of T3 Code's projects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Project {
    pub(crate) title: String,
    /// Its folder.
    pub(crate) root: PathBuf,
    /// The image T3 Code shows for it, from its folder.
    pub(crate) icon: Option<PathBuf>,
}

/// Its projects that are neither deleted nor archived, by folder, leaving out
/// its own folders (its scratch project for conversations of no project).
pub(crate) fn projects(database: &Path) -> rusqlite::Result<Vec<Project>> {
    // `~/.t3/userdata/statev2.sqlite`: T3 Code's folder is `~/.t3`.
    let own = database
        .parent()
        .and_then(Path::parent)
        .filter(|folder| folder.file_name().is_some_and(|name| name == ".t3"))
        .map(Path::to_path_buf);
    let connection = open(database)?;
    let mut statement = connection.prepare(
        "SELECT title, workspace_root, favicon_path
           FROM projection_projects
          WHERE deleted_at IS NULL AND archived_at IS NULL AND workspace_root <> ''
          ORDER BY workspace_root, rowid",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut found: Vec<Project> = Vec::new();
    for row in rows {
        let (title, root, icon) = row?;
        let root = PathBuf::from(root);
        if !root.is_absolute()
            || own.as_deref().is_some_and(|own| root.starts_with(own))
            || found.iter().any(|project| project.root == root)
        {
            continue;
        }
        // T3 Code keeps some icons relative to the project's folder.
        let icon = icon
            .filter(|icon| !icon.is_empty())
            .map(|icon| root.join(icon));
        found.push(Project { title, root, icon });
    }
    Ok(found)
}

/// Up to `limit` conversations, newest first.
pub(crate) fn list(database: &Path, limit: usize) -> rusqlite::Result<Vec<Conversation>> {
    let connection = open(database)?;
    let mut statement = connection.prepare(&format!(
        "{CONVERSATIONS} ORDER BY t.updated_at DESC LIMIT ?1"
    ))?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = statement.query_map(params![limit], conversation)?;
    let mut found = Vec::new();
    for row in rows {
        if let Some(conversation) = row? {
            found.push(conversation);
        }
    }
    Ok(found)
}

/// The conversation T3 Code calls `source`.
pub(crate) fn find(database: &Path, source: &str) -> rusqlite::Result<Option<Conversation>> {
    let connection = open(database)?;
    let mut statement = connection.prepare(&format!("{CONVERSATIONS} AND t.thread_id = ?1"))?;
    Ok(statement
        .query_row(params![source], conversation)
        .optional()?
        .flatten())
}

/// Claude Code's file for session `native` in the config folder `folder`:
/// under the folder named after `directory`, else under any project folder
/// (the session may have started elsewhere).
pub(crate) fn claude_session_file(
    folder: &Path,
    directory: &Path,
    native: &str,
) -> Option<PathBuf> {
    let projects = folder.join("projects");
    let name = format!("{native}.jsonl");
    let direct = projects
        .join(super::discover::claude_project(directory))
        .join(&name);
    if direct.is_file() {
        return Some(direct);
    }
    fs::read_dir(&projects)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(&name))
        .find(|path| path.is_file())
}

/// The earlier turns of a Claude Code session file, as thread records with
/// their own times: each prompt the user typed, the agent's replies to it
/// joined, and the turn's end. Tool calls, the agent's thinking, sub-agents
/// and Claude Code's own notes are left out; only the last `max_turns`
/// turns are kept.
pub(crate) fn claude_history(file: &Path, max_turns: usize) -> io::Result<Vec<(u64, ThreadEvent)>> {
    let reader = BufReader::new(fs::File::open(file)?);
    let mut turns: Vec<Turn> = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if ["isSidechain", "isMeta", "isCompactSummary"]
            .iter()
            .any(|flag| entry[*flag].as_bool() == Some(true))
        {
            continue;
        }
        let time = entry["timestamp"]
            .as_str()
            .and_then(millis)
            .unwrap_or_else(|| turns.last().map_or(0, |turn| turn.end));
        match entry["type"].as_str() {
            Some("user") => {
                if let Some(prompt) = typed_prompt(&entry["message"]["content"]) {
                    turns.push(Turn {
                        time,
                        prompt,
                        replies: Vec::new(),
                        end: time,
                    });
                }
            }
            Some("assistant") => {
                if let Some(turn) = turns.last_mut() {
                    let content = &entry["message"]["content"];
                    let texts = content.as_array().into_iter().flatten().filter_map(|part| {
                        (part["type"] == "text")
                            .then(|| part["text"].as_str())
                            .flatten()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                    });
                    turn.replies.extend(texts.map(str::to_owned));
                    turn.end = turn.end.max(time);
                }
            }
            _ => {}
        }
    }
    let skip = turns.len().saturating_sub(max_turns);
    let mut events = Vec::new();
    for (index, turn) in turns.into_iter().enumerate().skip(skip) {
        let cut = |mut text: String| {
            muxy_protocol::truncate_event_text(&mut text);
            text
        };
        events.push((
            turn.time,
            ThreadEvent::Prompt(PromptEvent {
                text: cut(turn.prompt),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
        ));
        if !turn.replies.is_empty() {
            events.push((
                turn.end,
                ThreadEvent::Text(ItemText {
                    item: format!("imported-{index}"),
                    text: cut(turn.replies.join("\n\n")),
                }),
            ));
        }
        events.push((
            turn.end,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        ));
    }
    Ok(events)
}

struct Turn {
    time: u64,
    prompt: String,
    replies: Vec<String>,
    end: u64,
}

/// Claude Code's own messages in the user's turn, not typed by the user.
const NOTES: [&str; 8] = [
    "<command-",
    "<local-command-",
    "<system-reminder>",
    "<bash-",
    "<task-notification>",
    "<ide_selection>",
    "<ide_opened_file>",
    "[Request interrupted",
];

/// What the user typed: text, not a tool's result, and not one of Claude
/// Code's own messages.
fn typed_prompt(content: &serde_json::Value) -> Option<String> {
    let text = match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty() && !NOTES.iter().any(|note| trimmed.starts_with(note)))
        .then(|| trimmed.to_owned())
}

/// `2026-12-02T05:31:01.262Z` as milliseconds since 1970.
pub(super) fn millis(text: &str) -> Option<u64> {
    let (date, time) = text.trim_end_matches('Z').split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    let millis: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    // Days from 1970-01-01 to the date (Howard Hinnant's days_from_civil).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_as_milliseconds() {
        assert_eq!(millis("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(millis("2026-11-04T06:40:45.285Z"), Some(1_793_774_445_285));
        assert_eq!(millis("2000-02-29T12:00:00Z"), Some(951_825_600_000));
        assert_eq!(millis("not a time"), None);
    }

    /// Prompts the user typed and the agent's text replies become turns;
    /// tool traffic, Claude Code's notes, thinking and sub-agents don't.
    #[test]
    fn a_claude_session_file_becomes_earlier_turns() {
        let folder = std::env::temp_dir().join(format!("atur-t3-history-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("session.jsonl");
        let lines = [
            r#"{"type":"user","timestamp":"2026-12-01T10:00:00.000Z","message":{"content":"Fix the bug"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:05.000Z","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Read","input":{}}]}}"#,
            r#"{"type":"user","timestamp":"2026-12-01T10:00:06.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"file"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:09.000Z","message":{"content":[{"type":"text","text":"Fixed it."}]}}"#,
            r#"{"type":"user","isMeta":true,"timestamp":"2026-12-01T10:01:00.000Z","message":{"content":"Caveat: local commands"}}"#,
            r#"{"type":"user","timestamp":"2026-12-01T10:01:00.000Z","message":{"content":"<command-name>/compact</command-name>"}}"#,
            r#"{"type":"user","isSidechain":true,"timestamp":"2026-12-01T10:01:30.000Z","message":{"content":"sub-agent task"}}"#,
            "not json",
            r#"{"type":"user","timestamp":"2026-12-01T10:02:00.000Z","message":{"content":[{"type":"text","text":"Now add tests"}]}}"#,
            r#"{"type":"user","message":{"content":"[Request interrupted by user]"}}"#,
            r#"{"type":"user","message":{"content":"<div> is wrong here"}}"#,
        ];
        fs::write(&file, lines.join("\n")).unwrap();
        let events = claude_history(&file, MAX_HISTORY_TURNS).unwrap();
        let texts: Vec<_> = events
            .iter()
            .map(|(_, event)| match event {
                ThreadEvent::Prompt(prompt) => format!("prompt: {}", prompt.text),
                ThreadEvent::Text(text) => format!("reply: {}", text.text),
                ThreadEvent::TurnFinished(_) => "end".to_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                "prompt: Fix the bug",
                "reply: Looking.\n\nFixed it.",
                "end",
                "prompt: Now add tests",
                "end",
                "prompt: <div> is wrong here",
                "end",
            ]
        );
        // Without a time, a record takes the one before it.
        assert_eq!(
            events.last().map(|(time, _)| *time),
            millis("2026-12-01T10:02:00.000Z")
        );
        assert_eq!(events[0].0, millis("2026-12-01T10:00:00.000Z").unwrap());
        assert_eq!(events[1].0, millis("2026-12-01T10:00:09.000Z").unwrap());

        let last = claude_history(&file, 1).unwrap();
        assert!(matches!(&last[0].1, ThreadEvent::Prompt(p) if p.text == "<div> is wrong here"));
        let _ = fs::remove_dir_all(&folder);
    }

    /// The listing reads T3 Code's tables and never writes to the file.
    #[test]
    fn conversations_are_read_from_a_read_only_database() {
        let folder = std::env::temp_dir().join(format!("atur-t3-db-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("statev2.sqlite");
        let _ = fs::remove_file(&path);
        // As T3 Code keeps it: in WAL mode, open for writing meanwhile.
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE orchestration_v2_projection_threads (
                     thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
                     active_provider_thread_id TEXT, updated_at TEXT, deleted_at TEXT,
                     archived_at TEXT, payload_json TEXT);
                 CREATE TABLE orchestration_v2_projection_provider_threads (
                     provider_thread_id TEXT PRIMARY KEY, payload_json TEXT);
                 CREATE TABLE projection_projects (
                     project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT);
                 INSERT INTO projection_projects VALUES ('p1', 'atur', '/home/dev/atur');
                 INSERT INTO orchestration_v2_projection_threads VALUES
                     ('t-old', 'p1', 'Older', 'pt-old', '2026-11-01T00:00:00.000Z', NULL,
                      '2026-11-02T00:00:00.000Z', '{}'),
                     ('t-new', 'p1', 'Newer', 'pt-new', '2026-12-01T00:00:00.000Z', NULL, NULL,
                      '{\"worktreePath\":\"/home/dev/wt\"}'),
                     ('t-gone', 'p1', 'Deleted', 'pt-gone', '2026-12-02T00:00:00.000Z',
                      '2026-12-02T00:00:00.000Z', NULL, '{}'),
                     ('t-acp', 'p1', 'Other agent', 'pt-acp', '2026-12-02T00:00:00.000Z', NULL,
                      NULL, '{}'),
                     ('t-sub', 'p1', 'Sub-agent', 'pt-sub', '2026-12-02T00:00:00.000Z', NULL, NULL,
                      '{\"lineage\":{\"relationshipToParent\":\"subagent\"}}'),
                     ('t-side', 'p1', 'Side chat', 'pt-side', '2026-12-02T00:00:00.000Z', NULL, NULL,
                      '{\"lineage\":{\"sideChat\":true}}');
                 INSERT INTO orchestration_v2_projection_provider_threads VALUES
                     ('pt-old', '{\"driver\":\"codex\",\"status\":\"stopped\",\"nativeThreadRef\":{\"nativeId\":\"codex-1\"}}'),
                     ('pt-new', '{\"driver\":\"claudeAgent\",\"status\":\"active\",\"providerInstanceId\":\"claudeAgent_2\",\"nativeThreadRef\":{\"nativeId\":\"5ca11941-b34c-4721-8ab8-1aa868bf200b\"}}'),
                     ('pt-gone', '{\"driver\":\"claudeAgent\",\"nativeThreadRef\":{\"nativeId\":\"x\"}}'),
                     ('pt-acp', '{\"driver\":\"acpRegistry\",\"nativeThreadRef\":{\"nativeId\":\"y\"}}'),
                     ('pt-sub', '{\"driver\":\"claudeAgent\",\"nativeThreadRef\":{\"nativeId\":\"z\"}}'),
                     ('pt-side', '{\"driver\":\"claudeAgent\",\"nativeThreadRef\":{\"nativeId\":\"w\"}}');",
            )
            .unwrap();
        let before = fs::read(&path).unwrap();
        let found = list(&path, 10).unwrap();
        assert_eq!(
            found.iter().map(|c| c.source.as_str()).collect::<Vec<_>>(),
            ["t-new", "t-old"]
        );
        let newer = &found[0];
        assert_eq!(newer.agent, AgentProvider::Claude);
        assert_eq!(newer.native, "5ca11941-b34c-4721-8ab8-1aa868bf200b");
        assert_eq!(newer.worktree, Some(PathBuf::from("/home/dev/wt")));
        assert_eq!(newer.project, "atur");
        assert_eq!(newer.updated, millis("2026-12-01T00:00:00.000Z").unwrap());
        // The worktree is gone here, so it runs in the project's folder.
        assert_eq!(newer.directory(), PathBuf::from("/home/dev/atur"));
        assert!(newer.running && !newer.archived);
        assert_eq!(newer.instance.as_deref(), Some("claudeAgent_2"));
        assert_eq!(found[1].agent, AgentProvider::Codex);
        assert!(!found[1].running && found[1].archived);
        assert_eq!(
            find(&path, "t-old").unwrap().map(|c| c.native),
            Some("codex-1".into())
        );
        assert_eq!(find(&path, "t-gone").unwrap(), None);
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "the database is unchanged"
        );
        assert!(
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
                .execute("DELETE FROM projection_projects", [])
                .is_err(),
            "a read-only connection can't write"
        );
        drop(writer);

        fs::write(
            folder.join("settings.json"),
            r#"{"providerInstances":{"claudeAgent_2":{"config":{"homePath":"/home/dev/.claude-hub"}},"claudeAgent":{"config":{}}}}"#,
        )
        .unwrap();
        assert_eq!(
            instance_home(&path, "claudeAgent_2"),
            Some(PathBuf::from("/home/dev/.claude-hub"))
        );
        assert_eq!(instance_home(&path, "claudeAgent"), None);
        let _ = fs::remove_dir_all(&folder);
    }

    /// Projects come with their icons, without deleted, archived or T3
    /// Code's own ones.
    #[test]
    fn projects_are_read_with_their_icons() {
        let folder = std::env::temp_dir().join(format!("atur-t3-projects-{}", std::process::id()));
        let userdata = folder.join(".t3/userdata");
        fs::create_dir_all(&userdata).unwrap();
        let path = userdata.join("statev2.sqlite");
        let _ = fs::remove_file(&path);
        assert!(projects(&path).is_err(), "no database there yet");
        let scratch = folder.join(".t3/scratch");
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE projection_projects (
                     project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
                     favicon_path TEXT, deleted_at TEXT, archived_at TEXT);
                 INSERT INTO projection_projects VALUES
                     ('p1', 'atur', '/home/dev/atur', 'apps/app/public/logo.svg', NULL, NULL),
                     ('p2', 'Kantor', '/home/dev/kantor', '/home/dev/kantor/icon.png', NULL, NULL),
                     ('p3', 'old', '/home/dev/old', NULL, NULL, '2026-11-02T00:00:00.000Z'),
                     ('p4', 'gone', '/home/dev/gone', NULL, '2026-11-02T00:00:00.000Z', NULL),
                     ('p5', 'No project', '{}', NULL, NULL, NULL),
                     ('p6', 'twice', '/home/dev/atur', NULL, NULL, NULL);",
                scratch.display()
            ))
            .unwrap();
        assert_eq!(
            projects(&path).unwrap(),
            [
                Project {
                    title: "atur".into(),
                    root: "/home/dev/atur".into(),
                    icon: Some("/home/dev/atur/apps/app/public/logo.svg".into()),
                },
                Project {
                    title: "Kantor".into(),
                    root: "/home/dev/kantor".into(),
                    icon: Some("/home/dev/kantor/icon.png".into()),
                },
            ]
        );
        let _ = fs::remove_dir_all(&folder);
    }
}
