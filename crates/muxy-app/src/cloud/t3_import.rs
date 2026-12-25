//! T3 Code's scheduled tasks as Atur automations: what each one can keep,
//! what will differ, why one can't come over, and making them, paused and
//! never twice.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use muxy_protocol::{AgentProvider, ProjectId, ScheduledTask};
use muxy_ui::tr;
use serde_json::{Value, json};

use super::api::{Api, ApiError};
use super::automation::{self, Automation, Features, schedule_summary};

const LEDGER: &str = "atur-t3-tasks.json";
/// The cloud's limits (`services/automations.ts`), in UTF-16 code units.
const NAME_LIMIT: usize = 120;
const PROMPT_LIMIT: usize = 32_000;
const MODEL_LIMIT: usize = 100;

/// One task as the list shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Assessment {
    /// When it runs, in words.
    pub(crate) schedule: String,
    /// Why it can't come over; empty when it can.
    pub(crate) blocked: Vec<String>,
    /// It loses its worktree: said loudly, and never picked by "Select all".
    pub(crate) warning: Option<String>,
    /// T3 Code runs it in a worktree, so an automation without one is warned
    /// about for as long as it has none.
    pub(crate) wants_worktree: bool,
    /// What else will behave differently here.
    pub(crate) differs: Vec<String>,
    /// The automation to make, without its machine; `None` when blocked.
    pub(crate) body: Option<Value>,
}

/// What `task` becomes at `now` (milliseconds since 1970).
pub(crate) fn assess(task: &ScheduledTask, now: u64) -> Assessment {
    let mut blocked = Vec::new();
    let mut differs = Vec::new();
    let mut warning = None;
    let (schedule, config) = schedule(task, now, &mut blocked);
    let continues = task.thread_mode == "continue";
    match task.thread_mode.as_str() {
        "continue" if task.thread.is_none() => blocked.push(
            tr!("It posts to a T3 Code conversation that isn't imported here; import that first (File → Import from T3 Code…)")
                .to_string(),
        ),
        "continue" | "new_thread" => {}
        "fresh_session" => differs.push(
            tr!("T3 Code keeps one thread and clears it for each run; Atur starts a new thread each run")
                .to_string(),
        ),
        other => blocked.push(tr!("Atur doesn't know its thread mode “%@”", other).to_string()),
    }
    if task.bad_days {
        blocked
            .push(tr!("Its weekdays can't be read, so it could run on the wrong days").to_string());
    }
    if !task.unknown.is_empty() {
        blocked.push(
            tr!(
                "Its schedule has settings Atur doesn't know: %@",
                &task.unknown.join(", ")
            )
            .to_string(),
        );
    }
    if task.gate {
        blocked.push(tr!("A gate script decides whether it runs, and Atur has none").to_string());
    }
    if task.plan {
        blocked.push(tr!("It runs in plan mode, and an automation can't").to_string());
    }
    if task.agent.is_none() && !continues {
        blocked.push(tr!("Atur can't run the agent “%@”", &task.driver).to_string());
    }
    let access = match task.access.as_str() {
        "full-access" => "full",
        "auto-accept-edits" => "edits",
        "approval-required" => "ask",
        "auto" => {
            differs.push(tr!("T3 Code's automatic approval mode becomes “Ask first”").to_string());
            "ask"
        }
        other => {
            blocked.push(tr!("Atur doesn't know its access “%@”", other).to_string());
            "ask"
        }
    };
    if continues {
        differs.push(if access == "full" {
            tr!("Runs with the thread's own model and access, not the task's").to_string()
        } else {
            tr!("Runs with the thread's own access, which is full for an imported conversation, not the task's")
                .to_string()
        });
    } else {
        new_thread_checks(task, &mut blocked, &mut differs);
        if !matches!(
            task.workspace.as_str(),
            "root" | "worktree" | "existing_worktree"
        ) {
            blocked.push(
                tr!("Atur doesn't know its workspace kind “%@”", &task.workspace).to_string(),
            );
        }
        warning = worktree_warning(task, access);
    }
    if task.steers {
        differs.push(tr!("Atur waits for a running turn to end; it doesn't steer it").to_string());
    }
    let worktree = (!continues && task.workspace == "worktree")
        .then(|| new_worktree(task, &mut blocked, &mut differs));
    if task.schedule == "interval" && task.at.is_none() {
        differs.push(
            tr!("T3 Code gives no next run, so its runs are counted from the import").to_string(),
        );
    }
    if task.thread_mode == "fresh_session" && task.schedule != "once" {
        differs.push(
            tr!("T3 Code waits for the previous run; Atur starts the next one anyway").to_string(),
        );
    }
    let model = task.model.as_deref().filter(|model| !model.is_empty());
    check_texts(task, model.filter(|_| !continues), &mut blocked);
    let body = config
        .filter(|_| blocked.is_empty())
        .map(|config| body_of(task, &config, access, worktree));
    Assessment {
        schedule,
        warning: warning.filter(|_| body.is_some()),
        wants_worktree: !continues && task.workspace != "root",
        blocked,
        differs,
        body,
    }
}

/// The automation to make of `task`, paused.
fn body_of(task: &ScheduledTask, config: &Value, access: &str, worktree: Option<Value>) -> Value {
    let continues = task.thread_mode == "continue";
    let model = task.model.as_deref().filter(|model| !model.is_empty());
    let mut body = json!({
        "name": name_of(task),
        "enabled": false,
        "trigger": "schedule",
        "config": config,
        "destination": if continues { "continue" } else { "new" },
        "agent": agent_key(task.agent),
        "model": if continues { None } else { model },
        "access": access,
        "prompt": task.prompt,
    });
    if let Some(thread) = task.thread.filter(|_| continues) {
        body["thread"] = json!(thread.get().to_string());
    }
    if let Some(project) = task.atur_project.filter(|_| !continues) {
        body["project"] = json!(project.to_string());
    }
    if let Some(worktree) = worktree {
        body["worktree"] = worktree;
    }
    body
}

/// The task's title as the cloud keeps a name: it trims them, and a later
/// match must find this one.
fn name_of(task: &ScheduledTask) -> String {
    let name = cut_utf16(task.title.trim(), NAME_LIMIT)
        .trim_end()
        .to_owned();
    if name.is_empty() {
        tr!("T3 Code task").to_string()
    } else {
        name
    }
}

/// The `worktree` setting of a task that makes a new one, and how Atur's
/// differs.
fn new_worktree(
    task: &ScheduledTask,
    blocked: &mut Vec<String>,
    differs: &mut Vec<String>,
) -> Value {
    let base = task.base_ref.as_deref().unwrap_or_default().trim();
    if !base.is_empty() && !automation::valid_base_ref(base) {
        blocked.push(tr!("Atur can't use its worktree's base “%@”", base).to_string());
    }
    if task.home_project {
        blocked
            .push(tr!("Home can't hold worktrees; its folder must be a Git project").to_string());
    }
    if task.thread_mode == "fresh_session" {
        differs.push(
            tr!("T3 Code keeps one worktree from run to run; Atur makes a new one each run, so files left in it don't carry over")
                .to_string(),
        );
    }
    if task.setup_script {
        differs.push(
            tr!("T3 Code runs the project's setup script in a new worktree; Atur doesn't")
                .to_string(),
        );
    }
    differs.push(
        tr!("Worktrees are made under ~/.atur-terminal/worktrees, not T3 Code's folder, and aren't removed")
            .to_string(),
    );
    automation::worktree_json(base, task.from_origin)
}

/// What running in the project's own folder means, for a task that had a
/// worktree of its own, which Atur can't be given.
fn worktree_warning(task: &ScheduledTask, access: &str) -> Option<String> {
    if matches!(task.workspace.as_str(), "root" | "worktree") {
        return None;
    }
    let text = match access {
        "full" => tr!("Runs with full access in the project's main folder, not in its worktree"),
        "edits" => {
            tr!("Edits files without asking in the project's main folder, not in its worktree")
        }
        _ => tr!("Runs in the project's main folder, not in its worktree; it asks before acting"),
    };
    Some(text.to_string())
}

/// Whether "Select all" takes a task: one that loses its worktree is ticked
/// by hand.
pub(crate) fn picked_by_select_all(assessed: &Assessment) -> bool {
    assessed.body.is_some() && assessed.warning.is_none()
}

/// What only a new thread takes from the task.
fn new_thread_checks(task: &ScheduledTask, blocked: &mut Vec<String>, differs: &mut Vec<String>) {
    if task.atur_project.is_none() {
        blocked.push(if let Some(outer) = &task.outer {
            tr!(
                "T3 Code runs it in %@, which is only inside the project %@; add %@ as a project first",
                &task.folder,
                outer,
                &task.folder
            )
            .to_string()
        } else if task.project.is_empty() {
            tr!("Its project is gone from T3 Code").to_string()
        } else {
            tr!(
                "The folder of “%@” isn't a project here; add it first",
                &task.project
            )
            .to_string()
        });
    }
    if !task.options.is_empty() {
        differs.push(tr!("Model settings not kept: %@", &task.options.join(", ")).to_string());
    }
    if let Some(folder) = &task.own_config {
        differs.push(
            tr!(
                "T3 Code runs Claude with the config folder %@; Atur's new thread doesn't",
                folder
            )
            .to_string(),
        );
    }
}

fn check_texts(task: &ScheduledTask, model: Option<&str>, blocked: &mut Vec<String>) {
    if task.prompt.trim().is_empty() {
        blocked.push(tr!("It has no prompt").to_string());
    }
    if task.prompt.encode_utf16().count() > PROMPT_LIMIT {
        blocked.push(tr!("Its prompt is longer than an automation takes").to_string());
    }
    if model.is_some_and(|model| model.encode_utf16().count() > MODEL_LIMIT) {
        blocked.push(tr!("The model name is too long").to_string());
    }
}

/// The schedule in words and as the cloud takes it.
fn schedule(task: &ScheduledTask, now: u64, blocked: &mut Vec<String>) -> (String, Option<Value>) {
    match task.schedule.as_str() {
        "once" => {
            let Some(at) = task.at else {
                blocked.push(tr!("Its time can't be read").to_string());
                return (tr!("Once").to_string(), None);
            };
            if at <= now {
                blocked.push(tr!("Its time has passed").to_string());
            }
            let words = match (&task.timezone, task.utc_offset) {
                (Some(zone), Some(offset)) => {
                    let local = at.saturating_add_signed(i64::from(offset) * 1000);
                    tr!("Once, %@ (%@)", &date_time(local), zone).to_string()
                }
                _ => tr!("Once, %@ UTC", &date_time(at)).to_string(),
            };
            (words, Some(json!({ "kind": "once", "at": at })))
        }
        "fixed_time" => {
            let time = clock(&task.time);
            let days: Vec<u8> = if task.days.is_empty() {
                (0..7).collect()
            } else {
                task.days.clone()
            };
            if time.is_none() {
                blocked.push(tr!("Its time can't be read").to_string());
            }
            if task.timezone.is_none() {
                blocked.push(tr!("This computer's time zone can't be told").to_string());
            }
            let config = json!({
                "kind": "daily",
                "time": time.as_deref().unwrap_or(&task.time),
                "days": days,
                "timezone": task.timezone.as_deref().unwrap_or("?"),
            });
            let words = schedule_summary(&config);
            let ready = time.is_some() && task.timezone.is_some();
            (words, ready.then_some(config))
        }
        "interval" => {
            let problem = automation::interval_problem(task.every_ms);
            let words = automation::every(task.every_ms);
            if let Some(problem) = problem {
                blocked.push(problem);
                return (words, None);
            }
            let mut config = json!({ "kind": "interval", "every_ms": task.every_ms });
            // Its runs keep T3 Code's times.
            if let Some(at) = task.at {
                config["anchor"] = json!(at);
            }
            (words, Some(config))
        }
        "webhook" => {
            blocked.push(
                tr!("Its senders would need a new URL and signature; make a webhook automation instead")
                    .to_string(),
            );
            (tr!("Webhook").to_string(), None)
        }
        other => {
            blocked.push(tr!("Atur doesn't know this kind of schedule").to_string());
            (other.to_owned(), None)
        }
    }
}

fn agent_key(agent: Option<AgentProvider>) -> &'static str {
    match agent {
        Some(AgentProvider::Codex) => "codex",
        Some(AgentProvider::Antigravity) => "antigravity",
        _ => "claude",
    }
}

/// `8:30` or `08:30` as `08:30`.
fn clock(time: &str) -> Option<String> {
    let (hour, minute) = time.split_once(':')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(hour) || hour.len() > 2 || !digits(minute) || minute.len() != 2 {
        return None;
    }
    let (hour, minute) = (hour.parse::<u8>().ok()?, minute.parse::<u8>().ok()?);
    (hour < 24 && minute < 60).then(|| format!("{hour:02}:{minute:02}"))
}

/// `2027-01-05 02:00`, of milliseconds since 1970 in whichever zone they are.
fn date_time(millis: u64) -> String {
    let minutes = millis / 60_000;
    // Howard Hinnant's civil_from_days.
    let days = minutes / 1440 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02}",
        minutes / 60 % 24,
        minutes % 60
    )
}

fn cut_utf16(text: &str, limit: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|character| {
            units += character.len_utf16();
            units <= limit
        })
        .collect()
}

/// A connected machine that has one of `projects`, this server's: the one
/// its automations must run on. `reply` is `GET /api/threads`.
pub(crate) fn machine_of(reply: &Value, projects: &[ProjectId]) -> Option<(String, String)> {
    let ids: Vec<String> = projects.iter().map(ToString::to_string).collect();
    reply["machines"].as_array()?.iter().find_map(|machine| {
        let here = machine["projects"].as_array()?.iter().any(|project| {
            project["id"]
                .as_str()
                .is_some_and(|id| ids.iter().any(|own| own == id))
        });
        here.then(|| {
            Some((
                machine["machine"].as_str()?.to_owned(),
                machine["name"].as_str().unwrap_or_default().to_owned(),
            ))
        })?
    })
}

/// What one T3 Code task became on this computer, and what the automation
/// does differently from it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Entry {
    pub(crate) automation: String,
    pub(crate) warning: Option<String>,
    pub(crate) differs: Vec<String>,
    /// T3 Code ran the task in a worktree.
    pub(crate) wants_worktree: bool,
}

impl Entry {
    /// What to warn about while it holds for `automation`, however it came
    /// to: a lost worktree first.
    pub(crate) fn warning_for(&self, automation: &Automation) -> Option<String> {
        if self.wants_worktree && !automation.worktree.is_object() {
            return Some(no_worktree(automation));
        }
        // The only other thing the cloud can drop.
        self.warning
            .clone()
            .filter(|_| automation.config["kind"] != "interval")
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            automation: value["automation"].as_str()?.to_owned(),
            warning: value["warning"].as_str().map(str::to_owned),
            differs: value["differs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|line| line.as_str().map(str::to_owned))
                .collect(),
            wants_worktree: value["wants_worktree"] == true,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "automation": self.automation,
            "warning": self.warning,
            "differs": self.differs,
            "wants_worktree": self.wants_worktree,
        })
    }
}

/// The record of what each T3 Code task became, by the task's id.
#[derive(Clone, Debug)]
pub(crate) struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub(crate) fn default_location() -> io::Result<Self> {
        muxy_core::dirs::muxy_dir().map(|directory| Self::new(directory.join(LEDGER)))
    }

    /// Empty when there is no file; an error when it can't be read, so it is
    /// never overwritten.
    pub(crate) fn load(&self) -> io::Result<HashMap<String, Entry>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(error) => return Err(error),
        };
        let made: HashMap<String, Value> = serde_json::from_slice(&bytes)?;
        Ok(made
            .into_iter()
            .filter_map(|(source, value)| Some((source, Entry::from_json(&value)?)))
            .collect())
    }

    fn save(&self, made: &HashMap<String, Entry>) -> io::Result<()> {
        let made: serde_json::Map<String, Value> = made
            .iter()
            .map(|(source, entry)| (source.clone(), entry.to_json()))
            .collect();
        let staging = self.path.with_extension("tmp");
        fs::write(&staging, serde_json::to_vec(&made)?)?;
        fs::rename(staging, &self.path)
    }
}

/// The automation that already is `task`: the one the ledger names while it
/// exists, else one with the same name, prompt and schedule, such as after a
/// reply that got lost or on another computer.
pub(crate) fn existing(
    listed: &Value,
    made: &HashMap<String, Entry>,
    source: &str,
    body: Option<&Value>,
) -> Option<String> {
    let automations = listed["automations"].as_array()?;
    let id = |automation: &Value| automation["id"].as_str().map(str::to_owned);
    if let Some(known) = made.get(source).map(|entry| &entry.automation)
        && automations
            .iter()
            .any(|automation| automation["id"].as_str() == Some(known.as_str()))
    {
        return Some(known.clone());
    }
    let body = body?;
    automations
        .iter()
        .find(|automation| {
            ["name", "prompt", "trigger", "destination"]
                .iter()
                .all(|key| automation[*key] == body[*key])
                && same_config(&automation["config"], &body["config"])
                && automation["project"].as_str() == body["project"].as_str()
                // The cloud answers `<machine>~<session>`.
                && automation["thread"]
                    .as_str()
                    .map(|thread| thread.rsplit_once('~').map_or(thread, |(_, session)| session))
                    == body["thread"].as_str()
        })
        .and_then(id)
}

fn same_config(one: &Value, other: &Value) -> bool {
    ["kind", "at", "time", "days", "timezone", "every_ms"]
        .iter()
        .all(|key| one[*key] == other[*key])
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    Created,
    /// Already an automation.
    Existed,
    /// Made, but not paused as asked: it may run.
    Unpaused {
        automation: String,
        error: String,
    },
    /// Made, but without `dropped`; paused unless `error` says otherwise.
    NotKept {
        automation: String,
        dropped: String,
        error: Option<String>,
    },
    Failed(String),
}

/// One task the user picked.
#[derive(Clone, Debug)]
pub(crate) struct Chosen {
    /// T3 Code's ID for it.
    pub(crate) source: String,
    pub(crate) body: Value,
    pub(crate) wants_worktree: bool,
    pub(crate) differs: Vec<String>,
}

/// Makes an automation of each of `tasks` on `machine` that has none yet,
/// always paused. Blocks.
pub(crate) fn import(
    api: &Api,
    ledger: &Ledger,
    machine: &str,
    tasks: &[Chosen],
) -> Result<Vec<(String, Outcome)>, ApiError> {
    // Two imports at once would both find nothing there.
    static IMPORTING: Mutex<()> = Mutex::new(());
    let _importing = IMPORTING.lock().unwrap_or_else(PoisonError::into_inner);
    let listed = api.automations()?;
    if !listed["automations"].is_array() {
        return Err(ApiError::Failed(
            tr!("Atur didn't list the automations").to_string(),
        ));
    }
    // Nothing is made whose differences couldn't be kept.
    let mut made = ledger
        .load()
        .and_then(|made| ledger.save(&made).map(|()| made))
        .map_err(|error| {
            ApiError::Failed(
                tr!("Couldn't keep the record of imports: %@", error.to_string()).to_string(),
            )
        })?;
    // From the list just read, so right before anything is made.
    let features = Features::from_list(&listed);
    let mut outcomes = Vec::new();
    for task in tasks {
        let known = existing(&listed, &made, &task.source, Some(&task.body));
        let (id, outcome) = if let Some(id) = known {
            (Some(id), Outcome::Existed)
        } else if !features.take(&task.body) {
            (None, Outcome::Failed(not_yet()))
        } else {
            match create(api, machine, &task.body) {
                Ok(made) => made,
                Err(ApiError::SignedOut) if outcomes.is_empty() => {
                    return Err(ApiError::SignedOut);
                }
                // What was done so far is still told.
                Err(ApiError::SignedOut) => break,
                Err(ApiError::Failed(message)) => (None, Outcome::Failed(message)),
            }
        };
        if let Some(id) = id {
            // A dropped worktree shows on the automation itself.
            let dropped = match &outcome {
                Outcome::NotKept { dropped, .. } if task.body["config"]["kind"] == "interval" => {
                    Some(tr!("Atur Cloud didn't keep %@; don't turn it on", dropped).to_string())
                }
                _ => None,
            };
            let entry = made.entry(task.source.clone()).or_default();
            if entry.automation != id || dropped.is_some() {
                *entry = Entry {
                    automation: id,
                    warning: dropped,
                    differs: task.differs.clone(),
                    wants_worktree: task.wants_worktree,
                };
            }
            entry.wants_worktree |= task.wants_worktree;
            // After each one, so a later failure forgets none. The file was
            // writable a moment ago; the match by content still holds.
            let _ = ledger.save(&made);
        }
        outcomes.push((task.source.clone(), outcome));
    }
    Ok(outcomes)
}

/// Makes one automation, and pauses it should the cloud have left it on.
fn create(api: &Api, machine: &str, body: &Value) -> Result<(Option<String>, Outcome), ApiError> {
    let mut body = body.clone();
    body["machine"] = json!(machine);
    body["enabled"] = json!(false);
    let reply = api.create(&body)?;
    let Some(id) = reply["automation"]["id"].as_str() else {
        let message = tr!("Atur didn't say what it made").to_string();
        return Ok((None, Outcome::Failed(message)));
    };
    let automation = id.to_owned();
    let dropped = automation::not_kept(&reply["automation"], &body);
    let on = reply["automation"]["enabled"] != false;
    // Paused by name when it may be on, or isn't what was asked for.
    let error = (on || dropped.is_some())
        .then(|| api.update(id, &json!({ "enabled": false })).err())
        .flatten()
        .map(|error| error.to_string());
    let outcome = match (dropped, error) {
        (Some(dropped), error) => Outcome::NotKept {
            automation,
            dropped,
            error,
        },
        (None, Some(error)) => Outcome::Unpaused { automation, error },
        (None, None) => Outcome::Created,
    };
    Ok((Some(id.to_owned()), outcome))
}

/// What a task that needs a newer cloud is told.
pub(crate) fn not_yet() -> String {
    tr!("Atur Cloud doesn't have intervals and worktrees yet; nothing was created").to_string()
}

pub(crate) fn without_worktree() -> String {
    tr!("Imported without its worktree: it runs in the project's main folder").to_string()
}

/// Whether the listed automation `id` runs in the main folder though `body`
/// asks for a new worktree.
pub(crate) fn lacks_worktree(listed: &Value, id: &str, body: &Value) -> bool {
    body["worktree"].is_object()
        && listed["automations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|automation| {
                automation["id"].as_str() == Some(id)
                    && automation["destination"] != "continue"
                    && !automation["worktree"].is_object()
            })
}

/// Gives the automation a task already became the worktree the task has,
/// changing nothing else, and says so only once the cloud shows it. Returns
/// what to tell when it was added but couldn't be recorded.
pub(crate) fn add_worktree(
    api: &Api,
    ledger: &Ledger,
    task: &Chosen,
    automation: &str,
) -> Result<Option<String>, ApiError> {
    let worktree = json!({ "worktree": task.body["worktree"] });
    if !Features::from_list(&api.automations()?).take(&worktree) {
        return Err(ApiError::Failed(not_yet()));
    }
    let reply = api.update(automation, &worktree)?;
    if let Some(dropped) = automation::not_kept(&reply["automation"], &worktree) {
        return Err(ApiError::Failed(
            tr!("Atur Cloud didn't keep %@", &dropped).to_string(),
        ));
    }
    let recorded = ledger.load().and_then(|mut made| {
        made.insert(
            task.source.clone(),
            Entry {
                automation: automation.to_owned(),
                warning: None,
                differs: task.differs.clone(),
                wants_worktree: true,
            },
        );
        ledger.save(&made)
    });
    Ok(recorded.err().map(|error| {
        tr!(
            "The worktree was added, but that couldn't be recorded here: %@",
            error.to_string()
        )
        .to_string()
    }))
}

/// The warning of an automation whose task had a worktree and that has none.
fn no_worktree(automation: &Automation) -> String {
    if automation.continues {
        tr!("Its T3 Code task used a worktree; it now runs in the chosen thread's folder")
    } else {
        match automation.access.as_str() {
            "full" => tr!("Its T3 Code task used a worktree; it runs with full access in the project's main folder"),
            "edits" => tr!("Its T3 Code task used a worktree; it edits files without asking in the project's main folder"),
            _ => tr!("Its T3 Code task used a worktree; it runs in the project's main folder and asks before acting"),
        }
    }
    .to_string()
}

#[cfg(test)]
mod tests;
