//! T3 Code's scheduled tasks, read without ever writing to its database, so a
//! client can make Atur Cloud automations of them. Webhook tokens and secrets
//! are never read.

use std::path::{Path, PathBuf};

use muxy_protocol::{AgentProvider, MAX_SCHEDULED_PROMPT, MAX_SCHEDULED_TASKS, ScheduledTask};

/// A task and what only the server can turn into ids.
#[derive(Debug)]
pub(crate) struct Task {
    /// Without `thread` and `atur_project`.
    pub(crate) wire: ScheduledTask,
    /// T3 Code's conversation a `continue` task posts to.
    pub(crate) conversation: Option<String>,
    /// Its project's folder.
    pub(crate) root: Option<PathBuf>,
    /// The provider instance it runs on.
    pub(crate) instance: String,
}

const TASKS: &str = "
    SELECT s.task_id, s.title, s.prompt, s.enabled, s.schedule_json, s.thread_id,
           s.workspace_strategy_json, s.model_selection_json, s.runtime_mode,
           s.interaction_mode, COALESCE(s.gate_script, ''), s.send_mode, s.thread_mode,
           COALESCE(p.title, ''), COALESCE(p.workspace_root, ''), s.next_run_at, p.scripts_json
      FROM scheduled_tasks s
      LEFT JOIN projection_projects p
        ON p.project_id = s.project_id AND p.deleted_at IS NULL
     ORDER BY p.title, s.title, s.task_id
     LIMIT ?1";

/// Its scheduled tasks. `timezone` is this computer's, which T3 Code's times
/// of day are in.
pub(crate) fn list(database: &Path, timezone: Option<&str>) -> rusqlite::Result<Vec<Task>> {
    let drivers = drivers(database);
    let connection = super::t3::open(database)?;
    let mut statement = connection.prepare(TASKS)?;
    let limit = i64::try_from(MAX_SCHEDULED_TASKS).unwrap_or(i64::MAX);
    let rows = statement.query_map([limit], |row| {
        let text = |index| {
            row.get::<_, Option<String>>(index)
                .map(Option::unwrap_or_default)
        };
        let json = |index| {
            text(index)
                .map(|text| serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default())
        };
        let schedule = json(4)?;
        let conversation = row.get::<_, Option<String>>(5)?;
        let workspace = json(6)?;
        let model = json(7)?;
        let root = text(14)?;
        let instance = clip(model["instanceId"].as_str().unwrap_or_default());
        let driver = drivers
            .get(&instance)
            .cloned()
            .unwrap_or_else(|| instance.clone());
        let kind = schedule["type"].as_str().unwrap_or_default();
        let at = schedule["runAt"].as_str().and_then(instant);
        let time = clip(schedule["timeOfDay"].as_str().unwrap_or_default());
        let (days, bad_days) = days(&schedule["weekdays"]);
        let next = row.get::<_, Option<String>>(15)?;
        let setup_script = json(16)?
            .as_array()
            .into_iter()
            .flatten()
            .any(|script| script["runOnWorktreeCreate"] == true);
        let task = ScheduledTask {
            source: text(0)?,
            title: clip(&text(1)?),
            prompt: cut(&text(2)?, MAX_SCHEDULED_PROMPT),
            enabled: row.get::<_, i64>(3)? != 0,
            schedule: clip(kind),
            at: if kind == "interval" {
                next.as_deref().and_then(instant)
            } else {
                at
            },
            time,
            days,
            every_ms: schedule["everyMs"].as_u64().unwrap_or(0),
            timezone: matches!(kind, "once" | "fixed_time")
                .then(|| timezone.map(clip))
                .flatten(),
            // Worked out from the schedule, not copied from T3 Code.
            next_run: None,
            unknown: unknown(kind, &schedule),
            bad_days: kind == "fixed_time" && bad_days,
            folder: clip(&root),
            outer: None,
            utc_offset: None,
            thread_mode: clip(&text(12)?),
            thread: None,
            workspace: clip(workspace["type"].as_str().unwrap_or_default()),
            agent: match driver.as_str() {
                "claudeAgent" => Some(AgentProvider::Claude),
                "codex" => Some(AgentProvider::Codex),
                "antigravity" => Some(AgentProvider::Antigravity),
                _ => None,
            },
            driver,
            model: model["model"].as_str().map(clip),
            options: options(&model["options"]),
            access: clip(&text(8)?),
            plan: text(9)? == "plan",
            gate: !text(10)?.trim().is_empty(),
            steers: text(11)? == "auto",
            own_config: None,
            project: clip(&text(13)?),
            atur_project: None,
            base_ref: workspace["baseRef"]
                .as_str()
                .filter(|base| !base.is_empty())
                .map(clip),
            from_origin: workspace["startFromOrigin"] == true,
            home_project: false,
            setup_script,
        };
        Ok(Task {
            wire: task,
            conversation,
            root: Some(PathBuf::from(root)).filter(|root| root.is_absolute()),
            instance,
        })
    })?;
    rows.filter(|row| {
        row.as_ref().map_or(true, |row| {
            !row.wire.source.is_empty() && row.wire.source.len() <= muxy_protocol::MAX_AGENT_NAME
        })
    })
    .collect()
}

/// Each provider instance's driver, from T3 Code's settings.
fn drivers(database: &Path) -> std::collections::HashMap<String, String> {
    let settings = std::fs::read(database.with_file_name("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .unwrap_or_default();
    settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, instance)| Some((id.clone(), clip(instance["driver"].as_str()?))))
        .collect()
}

/// The weekdays, and whether any of them couldn't be read; absent or none
/// means every day.
fn days(value: &serde_json::Value) -> (Vec<u8>, bool) {
    let Some(listed) = value.as_array() else {
        return (Vec::new(), !value.is_null());
    };
    let mut days: Vec<u8> = listed
        .iter()
        .filter_map(|day| u8::try_from(day.as_u64()?).ok().filter(|day| *day < 7))
        .collect();
    let bad = days.len() != listed.len();
    days.sort_unstable();
    days.dedup();
    (days, bad)
}

/// The settings of a schedule of `kind` this build would lose.
fn unknown(kind: &str, schedule: &serde_json::Value) -> Vec<String> {
    let known: &[&str] = match kind {
        "once" => &["runAt"],
        "fixed_time" => &["timeOfDay", "weekdays"],
        "interval" => &["everyMs"],
        // Never imported, whatever it holds.
        _ => return Vec::new(),
    };
    schedule
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| *key != "type" && !value.is_null() && !known.contains(&key.as_str()))
        .map(|(key, _)| clip(key))
        .take(16)
        .collect()
}

/// Model options that change something: `fastMode` off is the default.
fn options(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let id = option["id"].as_str()?;
            let value = match &option["value"] {
                serde_json::Value::Bool(false) if id == "fastMode" => return None,
                serde_json::Value::Null => return None,
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            Some(clip(&format!("{id}={value}")))
        })
        .take(16)
        .collect()
}

/// An ISO 8601 instant with `Z` or an offset; one without either names no
/// instant.
fn instant(text: &str) -> Option<u64> {
    if let Some(utc) = text.strip_suffix('Z') {
        return super::t3::millis(utc);
    }
    let at = text.len().checked_sub(6)?;
    let (local, offset) = (text.get(..at)?, text.get(at..)?);
    let sign: i64 = match offset.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let (hours, minutes) = offset.get(1..)?.split_once(':')?;
    let shift = sign * (hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?) * 60_000;
    u64::try_from(i64::try_from(super::t3::millis(local)?).ok()? - shift).ok()
}

const DAY_MS: i64 = 86_400_000;

/// Seconds this computer's zone is ahead of UTC at `at`.
#[allow(
    unsafe_code,
    reason = "localtime_r is the only reader of the zone's rules here"
)]
pub(crate) fn utc_offset(at: u64) -> Option<i32> {
    let seconds = libc::time_t::try_from(at / 1000).ok()?;
    // SAFETY: `tm` is plain data that localtime_r fills; both pointers are to
    // locals that outlive the call.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let filled = unsafe { libc::localtime_r(&raw const seconds, &raw mut parts) };
    (!filled.is_null())
        .then(|| i32::try_from(parts.tm_gmtoff).ok())
        .flatten()
}

/// The first time after `now` of a schedule that repeats every `every`
/// milliseconds counted from `anchor`, as Atur Cloud's `nextRun` finds it.
pub(crate) fn next_interval(anchor: u64, every: u64, now: u64) -> Option<u64> {
    if anchor > now {
        return Some(anchor);
    }
    let periods = (now - anchor).checked_div(every)? + 1;
    anchor.checked_add(periods.checked_mul(every)?)
}

/// The first time after `now` it is `time` on one of `days` (none meaning
/// every day), as Atur Cloud's `nextRun` finds it: `offset` gives the zone's
/// seconds ahead of UTC at an instant, and a time skipped or repeated by
/// daylight saving takes the later instant.
pub(crate) fn next_daily(
    time: &str,
    days: &[u8],
    now: u64,
    offset: impl Fn(u64) -> Option<i32>,
) -> Option<u64> {
    let (hour, minute) = time.split_once(':')?;
    let (hour, minute) = (hour.parse::<i64>().ok()?, minute.parse::<i64>().ok()?);
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let ahead = |at: i64| Some(i64::from(offset(u64::try_from(at).ok()?)?) * 1000);
    let now = i64::try_from(now).ok()?;
    let today = (now + ahead(now)?).div_euclid(DAY_MS);
    (today..today + 9).find_map(|day| {
        // 1970-01-01 was a Thursday; 0 is Sunday.
        let weekday = u8::try_from((day + 4).rem_euclid(7)).ok()?;
        if !days.is_empty() && !days.contains(&weekday) {
            return None;
        }
        let guess = day * DAY_MS + (hour * 60 + minute) * 60_000;
        let first = guess - ahead(guess)?;
        let at = first.max(guess - ahead(first)?);
        u64::try_from(at).ok().filter(|_| at > now)
    })
}

fn cut(text: &str, limit: usize) -> String {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn clip(text: &str) -> String {
    cut(text, muxy_protocol::MAX_LINK_TITLE)
}

/// The time zone this computer is set to (`TZ`, then `/etc/localtime`);
/// `None` rather than a guess.
pub(crate) fn local_timezone() -> Option<String> {
    let zone = |name: &str| {
        let name = name.trim().trim_start_matches(':');
        (!name.is_empty() && !name.starts_with('/') && (name.contains('/') || name == "UTC"))
            .then(|| name.to_owned())
    };
    match std::env::var("TZ") {
        // T3 Code's server may not share it, but it is what this computer
        // was told; one that names no zone says nothing.
        Ok(name) if !name.trim().is_empty() => zone(&name),
        _ => {
            let link = std::fs::read_link("/etc/localtime").ok()?;
            zone(link.to_string_lossy().split_once("zoneinfo/")?.1)
        }
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    #[test]
    fn instants_honour_their_offset() {
        let utc = instant("2027-01-05T02:00:00.000Z");
        assert!(utc.is_some());
        assert_eq!(instant("2027-01-05T09:00:00.000+07:00"), utc);
        assert_eq!(instant("2027-01-04T21:00:00-05:00"), utc);
        assert_eq!(instant("2027-01-05T09:00:00"), None);
    }

    #[test]
    fn an_interval_is_counted_from_its_anchor() {
        assert_eq!(next_interval(100, 10, 50), Some(100));
        assert_eq!(next_interval(100, 10, 100), Some(110));
        assert_eq!(next_interval(100, 10, 135), Some(140));
        assert_eq!(next_interval(100, 0, 135), None);
    }

    #[test]
    fn what_a_schedule_holds_beyond_the_known_is_named() {
        let value = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        let schedule = value(r#"{"type":"fixed_time","timeOfDay":"09:00","everyOtherWeek":true}"#);
        assert_eq!(unknown("fixed_time", &schedule), ["everyOtherWeek"]);
        assert_eq!(days(&value("null")), (Vec::new(), false));
        assert_eq!(days(&value("[]")), (Vec::new(), false));
        assert_eq!(days(&value(r#"["mon"]"#)), (Vec::new(), true));
        assert_eq!(days(&value("[1, 7]")), (vec![1], true));
        assert_eq!(days(&value(r#""monday""#)), (Vec::new(), true));
    }

    #[test]
    fn the_next_run_is_the_later_instant_around_daylight_saving() {
        let at = |text: &str| instant(text).unwrap();
        // Central European time: forward 2027-03-28 01:00Z, back 2027-10-31 01:00Z.
        let zone = |now: u64| {
            let summer = now >= at("2027-03-28T01:00:00Z") && now < at("2027-10-31T01:00:00Z");
            Some(if summer { 7200 } else { 3600 })
        };
        let next = |time: &str, after: &str| next_daily(time, &[], at(after), zone).unwrap();
        // 02:30 doesn't exist that night, and happens twice the other.
        assert_eq!(
            next("02:30", "2027-03-27T12:00:00Z"),
            at("2027-03-28T01:30:00Z")
        );
        assert_eq!(
            next("02:30", "2027-10-30T12:00:00Z"),
            at("2027-10-31T01:30:00Z")
        );
        // Sunday first: from Friday 2027-01-01, the next Monday.
        assert_eq!(
            next_daily("09:00", &[1], at("2027-01-01T00:00:00Z"), zone),
            Some(at("2027-01-04T08:00:00Z"))
        );
    }

    /// The shapes T3 Code writes are read, its tables stay as they were and
    /// no webhook token leaves them.
    #[test]
    fn tasks_are_read_without_changing_the_database() {
        let folder = std::env::temp_dir().join(format!("atur-t3-tasks-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("statev2.sqlite");
        let _ = std::fs::remove_file(&path);
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                r#"CREATE TABLE scheduled_tasks (
                     task_id TEXT PRIMARY KEY, title TEXT, prompt TEXT, enabled INTEGER,
                     schedule_json TEXT, project_id TEXT, thread_id TEXT,
                     workspace_strategy_json TEXT, model_selection_json TEXT, runtime_mode TEXT,
                     interaction_mode TEXT, next_run_at TEXT, webhook_token TEXT,
                     webhook_secret TEXT, thread_mode TEXT, gate_script TEXT, send_mode TEXT);
                   CREATE TABLE projection_projects (
                     project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, deleted_at TEXT,
                     scripts_json TEXT);
                   INSERT INTO projection_projects VALUES ('p1', 'demo', '/home/dev/demo', NULL,
                     '[{"id":"setup","runOnWorktreeCreate":true}]');
                   INSERT INTO scheduled_tasks VALUES
                     ('a', 'Weekly', 'Say hello', 1,
                      '{"type":"fixed_time","timeOfDay":"08:30","weekdays":[5,1,1]}', 'p1', 't9',
                      '{"type":"worktree","baseRef":"main"}',
                      '{"instanceId":"work","model":"m","options":[{"id":"fastMode","value":false},{"id":"effort","value":"high"}]}',
                      'full-access', 'default', '2027-01-04T01:30:00.000Z', NULL, NULL,
                      'continue', NULL, 'queue'),
                     ('b', 'Hook', 'Say bye', 0, '{"type":"webhook"}', 'gone', NULL,
                      '{"type":"root"}', '{"instanceId":"codex","model":"m"}', 'approval-required',
                      'plan', NULL, 'token-123', 'secret-456', 'new_thread', 'exit 0', 'auto');"#,
            )
            .unwrap();
        std::fs::write(
            folder.join("settings.json"),
            r#"{"providerInstances":{"work":{"driver":"claudeAgent"}}}"#,
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let tasks = list(&path, Some("Asia/Jakarta")).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let found = format!("{tasks:?}");
        assert!(!found.contains("token-123") && !found.contains("secret-456"));

        let hook = &tasks[0];
        assert_eq!(hook.wire.schedule, "webhook");
        assert!(hook.wire.plan && hook.wire.gate && hook.wire.steers && !hook.wire.enabled);
        assert_eq!(hook.wire.agent, Some(AgentProvider::Codex));
        assert_eq!(hook.root, None);

        let weekly = &tasks[1].wire;
        assert_eq!(weekly.days, [1, 5]);
        assert_eq!(weekly.timezone.as_deref(), Some("Asia/Jakarta"));
        assert_eq!(weekly.agent, Some(AgentProvider::Claude));
        assert_eq!(weekly.options, ["effort=high"]);
        assert!(weekly.unknown.is_empty() && !weekly.bad_days);
        assert_eq!(weekly.base_ref.as_deref(), Some("main"));
        assert!(weekly.setup_script && !weekly.from_origin);
        assert_eq!(tasks[1].conversation.as_deref(), Some("t9"));
        assert_eq!(tasks[1].root, Some(PathBuf::from("/home/dev/demo")));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
