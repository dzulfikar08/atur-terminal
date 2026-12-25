//! Automations as the cloud sends them, and the form that makes or changes
//! one. The rules mirror the cloud's (`services/automations.ts`), which stays
//! the judge: these checks only save a round trip.

use std::collections::HashMap;

use serde_json::{Value, json};

use muxy_ui::tr;

pub(crate) const AGENTS: [(&str, &str); 4] = [
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("antigravity", "Antigravity"),
    ("zai", "Z.ai"),
];
const NAME_LIMIT: usize = 120;
const PROMPT_LIMIT: usize = 32_000;
const MODEL_LIMIT: usize = 100;
const EVENT_LIMIT: usize = 64;
const EVENTS_LIMIT: usize = 20;
const ZONE_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Trigger {
    Schedule,
    Webhook,
    Issue,
}

impl Trigger {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "schedule" => Some(Self::Schedule),
            "webhook" => Some(Self::Webhook),
            "issue" => Some(Self::Issue),
            _ => None,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Webhook => "webhook",
            Self::Issue => "issue",
        }
    }
}

// The wire of interval schedules and "new worktree each run"
// (`services/automations.ts`). Everything that names their fields is here.

pub(crate) const MIN_INTERVAL_MS: u64 = 5 * MINUTE_MS;
pub(crate) const MAX_INTERVAL_MS: u64 = 30 * DAY_MS;
const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
const BASE_REF_LIMIT: usize = 200;
/// The first bridge that can start a thread in a new worktree.
const WORKTREE_BRIDGE: (u64, u64) = (0, 5);

/// The unit an interval is typed in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Unit {
    Minutes,
    #[default]
    Hours,
    Days,
}

impl Unit {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Minutes => "minutes",
            Self::Hours => "hours",
            Self::Days => "days",
        }
    }

    pub(crate) fn parse(text: &str) -> Self {
        match text {
            "minutes" => Self::Minutes,
            "days" => Self::Days,
            _ => Self::Hours,
        }
    }

    fn millis(self) -> u64 {
        match self {
            Self::Minutes => MINUTE_MS,
            Self::Hours => HOUR_MS,
            Self::Days => DAY_MS,
        }
    }

    /// The largest unit `millis` is a whole number of, and that number.
    pub(crate) fn of(millis: u64) -> (u64, Self) {
        let unit = [Self::Days, Self::Hours]
            .into_iter()
            .find(|unit| millis.is_multiple_of(unit.millis()))
            .unwrap_or(Self::Minutes);
        (millis / unit.millis(), unit)
    }
}

/// `every 12 hours`, in words.
pub(crate) fn every(millis: u64) -> String {
    let (count, unit) = Unit::of(millis);
    let count_text = count.to_string();
    match (unit, count) {
        (Unit::Minutes, 1) => tr!("every minute").to_string(),
        (Unit::Minutes, _) => tr!("every %@ minutes", &count_text).to_string(),
        (Unit::Hours, 1) => tr!("every hour").to_string(),
        (Unit::Hours, _) => tr!("every %@ hours", &count_text).to_string(),
        (Unit::Days, 1) => tr!("every 24 hours").to_string(),
        (Unit::Days, _) => tr!("every %@ days", &count_text).to_string(),
    }
}

/// Why the cloud wouldn't take an interval of `millis`; it is never rounded.
pub(crate) fn interval_problem(millis: u64) -> Option<String> {
    if !millis.is_multiple_of(MINUTE_MS) {
        Some(tr!("Atur's intervals are whole minutes").to_string())
    } else if millis < MIN_INTERVAL_MS {
        Some(tr!("Atur's shortest interval is 5 minutes").to_string())
    } else if millis > MAX_INTERVAL_MS {
        Some(tr!("Atur's longest interval is 30 days").to_string())
    } else {
        None
    }
}

/// Whether the cloud and the bridge take `base` as a worktree's base.
pub(crate) fn valid_base_ref(base: &str) -> bool {
    let bytes = base.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.len() <= BASE_REF_LIMIT
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(byte))
        && !base.contains("..")
        && !base.contains("//")
        && !base.ends_with('/')
        && !base.ends_with('.')
        // Case matters, as in the cloud's check.
        && base.strip_suffix(".lock").is_none()
}

/// The `worktree` object of a request; an empty base is the default branch.
pub(crate) fn worktree_json(base: &str, from_origin: bool) -> Value {
    let base = base.trim();
    json!({
        "base_ref": (!base.is_empty()).then_some(base),
        "from_origin": from_origin,
    })
}

/// Whether the cloud kept what `body` asked for: its worktree and, for an
/// interval, the schedule. Says what it dropped.
pub(crate) fn not_kept(automation: &Value, body: &Value) -> Option<String> {
    let asked = &body["worktree"];
    if asked.is_object()
        && ["base_ref", "from_origin"]
            .iter()
            .any(|key| automation["worktree"][*key] != asked[*key])
    {
        return Some(tr!("the new worktree for each run").to_string());
    }
    let asked = &body["config"];
    if asked["kind"] == "interval"
        && ["kind", "every_ms"]
            .iter()
            .any(|key| automation["config"][*key] != asked[*key])
    {
        return Some(tr!("the interval schedule").to_string());
    }
    None
}

/// What the cloud says it has beyond one-time and daily schedules: the
/// `features` of its list of automations. A cloud without the field has
/// neither; an unread list says nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Features {
    pub(crate) interval: bool,
    pub(crate) worktree: bool,
}

impl Features {
    pub(crate) fn from_list(listed: &Value) -> Self {
        let has = |name: &str| {
            listed["features"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|feature| feature == name)
        };
        Self {
            interval: has("interval"),
            worktree: has("worktree"),
        }
    }

    /// Whether the cloud takes everything `body` asks for.
    pub(crate) fn take(self, body: &Value) -> bool {
        (self.worktree || !body["worktree"].is_object())
            && (self.interval || body["config"]["kind"] != "interval")
    }
}

/// A run's detail the cloud marks as one whose thread may exist.
pub(crate) const MAY_HAVE_STARTED: &str = "MAY HAVE STARTED";

/// One run of an automation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Run {
    pub(crate) source: String,
    pub(crate) status: String,
    /// `<machine>~<session>`, or a bare session.
    pub(crate) thread: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) created_at: i64,
}

impl Run {
    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            source: value["source"].as_str()?.to_owned(),
            status: value["status"].as_str()?.to_owned(),
            thread: text(&value["thread"]),
            detail: text(&value["detail"]),
            created_at: value["created_at"].as_i64().unwrap_or_default(),
        })
    }

    /// The thread's session number, for a thread of this computer's server.
    pub(crate) fn session(&self) -> Option<u64> {
        let thread = self.thread.as_deref()?;
        let session = thread
            .rsplit_once('~')
            .map_or(thread, |(_, session)| session);
        session.parse().ok().filter(|session| *session > 0)
    }
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// An automation of the user's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Automation {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) trigger: Trigger,
    pub(crate) config: Value,
    pub(crate) machine: String,
    pub(crate) continues: bool,
    pub(crate) thread: Option<String>,
    pub(crate) agent: String,
    pub(crate) model: Option<String>,
    pub(crate) access: String,
    pub(crate) prompt: String,
    /// The terminal project new threads start in; `None` is Home.
    pub(crate) project: Option<String>,
    /// `null` without a new worktree each run.
    pub(crate) worktree: Value,
    pub(crate) next_run_at: Option<i64>,
    pub(crate) last_run_at: Option<i64>,
    pub(crate) webhook_url: Option<String>,
    pub(crate) last_run: Option<Run>,
}

impl Automation {
    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            id: value["id"].as_str()?.to_owned(),
            name: value["name"].as_str()?.to_owned(),
            enabled: value["enabled"].as_bool().unwrap_or(false),
            trigger: Trigger::parse(value["trigger"].as_str()?)?,
            config: value["config"].clone(),
            machine: value["machine"].as_str().unwrap_or_default().to_owned(),
            continues: value["destination"] == "continue",
            thread: text(&value["thread"]),
            agent: value["agent"].as_str().unwrap_or("claude").to_owned(),
            model: text(&value["model"]),
            access: value["access"].as_str().unwrap_or("ask").to_owned(),
            prompt: value["prompt"].as_str().unwrap_or_default().to_owned(),
            project: text(&value["project"]),
            worktree: value["worktree"].clone(),
            next_run_at: value["next_run_at"].as_i64(),
            last_run_at: value["last_run_at"].as_i64(),
            webhook_url: text(&value["webhook_url"]),
            last_run: Run::from_json(&value["last_run"]),
        })
    }

    /// The automations of a list reply; one the app can't read is left out.
    pub(crate) fn list_from_json(reply: &Value) -> Vec<Self> {
        reply["automations"]
            .as_array()
            .map_or_default(|list| list.iter().filter_map(Self::from_json).collect())
    }

    /// When it fires, in words.
    pub(crate) fn trigger_summary(&self) -> String {
        match self.trigger {
            Trigger::Schedule => schedule_summary(&self.config),
            Trigger::Webhook => {
                let events = strings(&self.config["events"]);
                if events.is_empty() {
                    tr!("Webhook, any event").to_string()
                } else {
                    tr!("Webhook: %@", &events.join(", ")).to_string()
                }
            }
            Trigger::Issue => tr!("When an issue gets the label").to_string(),
        }
    }
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().map_or_default(|list| {
        list.iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    })
}

fn day_name(day: usize) -> String {
    match day {
        0 => tr!("Sun"),
        1 => tr!("Mon"),
        2 => tr!("Tue"),
        3 => tr!("Wed"),
        4 => tr!("Thu"),
        5 => tr!("Fri"),
        _ => tr!("Sat"),
    }
    .to_string()
}

pub(super) fn schedule_summary(config: &Value) -> String {
    match config["kind"].as_str() {
        Some("once") => return tr!("Once").to_string(),
        Some("interval") => return every(config["every_ms"].as_u64().unwrap_or_default()),
        Some("daily") => {}
        _ => return tr!("A schedule this version doesn't know").to_string(),
    }
    let days: Vec<usize> = config["days"].as_array().map_or_default(|days| {
        days.iter()
            .filter_map(|day| usize::try_from(day.as_u64()?).ok())
            .collect()
    });
    let when = if days.len() == 7 {
        tr!("every day").to_string()
    } else if days == [1, 2, 3, 4, 5] {
        tr!("weekdays").to_string()
    } else {
        days.iter()
            .map(|day| day_name(*day))
            .collect::<Vec<_>>()
            .join(", ")
    };
    tr!(
        "%@ %@ (%@)",
        config["time"].as_str().unwrap_or("?"),
        &when,
        config["timezone"].as_str().unwrap_or("?")
    )
    .to_string()
}

/// A terminal project of a machine, as `GET /api/threads` lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Project {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) home: bool,
}

impl Project {
    /// Each listed machine's projects, by machine id.
    pub(crate) fn by_machine(reply: &Value) -> HashMap<String, Vec<Self>> {
        reply["machines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|machine| {
                let projects = machine["projects"]
                    .as_array()?
                    .iter()
                    .filter_map(|project| {
                        Some(Self {
                            id: project["id"].as_str()?.to_owned(),
                            name: project["name"].as_str()?.to_owned(),
                            home: project["home"] == true,
                        })
                    })
                    .collect();
                Some((machine["machine"].as_str()?.to_owned(), projects))
            })
            .collect()
    }
}

/// A machine the user connected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Machine {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) online: bool,
    /// Its bridge is known to be unable to start threads in new worktrees.
    pub(crate) no_worktrees: bool,
}

/// From the bridge's backend and version; `false` when they aren't known.
fn bridge_lacks_worktrees(machine: &Value) -> bool {
    if machine["backend"]
        .as_str()
        .is_some_and(|backend| backend != "atur-terminal")
    {
        return true;
    }
    machine["version"].as_str().is_some_and(|version| {
        let mut parts = version.split('.').map(str::parse::<u64>);
        matches!(
            (parts.next(), parts.next()),
            (Some(Ok(major)), Some(Ok(minor))) if (major, minor) < WORKTREE_BRIDGE
        )
    })
}

impl Machine {
    pub(crate) fn list_from_json(reply: &Value) -> Vec<Self> {
        reply["machines"].as_array().map_or_default(|list| {
            list.iter()
                .filter_map(|machine| {
                    Some(Self {
                        id: machine["id"].as_str()?.to_owned(),
                        name: machine["name"].as_str()?.to_owned(),
                        online: machine["online"].as_bool().unwrap_or(false),
                        no_worktrees: bridge_lacks_worktrees(machine),
                    })
                })
                .collect()
        })
    }
}

/// What the form holds. Texts stay texts until [`Draft::create_body`] or
/// [`Draft::update_body`] checks them.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(clippy::struct_excessive_bools, reason = "the form's own switches")]
pub(crate) struct Draft {
    /// Set when editing.
    pub(crate) id: Option<String>,
    pub(crate) trigger: Trigger,
    pub(crate) machine: String,
    pub(crate) continues: bool,
    pub(crate) agent: String,
    pub(crate) access: String,
    /// Sunday first, as the cloud numbers them.
    pub(crate) days: [bool; 7],
    /// A schedule this form doesn't edit: one-time, or unknown to it.
    pub(crate) once: bool,
    pub(crate) config: Value,
    /// A schedule that repeats every so often, not at a time of day.
    pub(crate) interval: bool,
    pub(crate) unit: Unit,
    /// The terminal project of new threads; `None` is Home.
    pub(crate) project: Option<String>,
    /// The chosen project is Home or none: no worktree there.
    pub(crate) at_home: bool,
    pub(crate) worktree: bool,
    pub(crate) from_origin: bool,
    /// The automation as loaded, so only what the user changed is sent.
    pub(crate) was: Option<Box<Automation>>,
}

/// A field of the form a check can name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Field {
    Name,
    Machine,
    Model,
    Prompt,
    Thread,
    Project,
    BaseRef,
    Time,
    Timezone,
    Events,
    Every,
    Days,
    Access,
}

/// Why the form can't be sent, and the field it is about, if one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Invalid {
    pub(crate) field: Option<Field>,
    pub(crate) text: String,
}

impl Invalid {
    fn at(field: Field, text: impl Into<String>) -> Self {
        Self {
            field: Some(field),
            text: text.into(),
        }
    }

    fn plain(text: impl Into<String>) -> Self {
        Self {
            field: None,
            text: text.into(),
        }
    }
}

/// The texts of the form's fields.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Fields {
    pub(crate) name: String,
    pub(crate) thread: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
    pub(crate) time: String,
    pub(crate) timezone: String,
    pub(crate) events: String,
    pub(crate) every: String,
    pub(crate) base_ref: String,
}

impl Draft {
    /// A new schedule that runs on weekdays.
    pub(crate) fn new(machine: String) -> Self {
        Self {
            id: None,
            trigger: Trigger::Schedule,
            machine,
            continues: false,
            agent: "claude".into(),
            access: "ask".into(),
            days: [false, true, true, true, true, true, false],
            once: false,
            config: Value::Null,
            interval: false,
            unit: Unit::default(),
            project: None,
            at_home: true,
            worktree: false,
            from_origin: false,
            was: None,
        }
    }

    /// Whether the cloud takes a new worktree for these runs: new threads in
    /// a project that isn't Home.
    pub(crate) fn worktree_allowed(&self) -> bool {
        !self.continues && !self.at_home && self.project.is_some()
    }

    /// The `worktree` these settings ask for, keeping what this version
    /// doesn't know of it.
    fn worktree_value(&self, fields: &Fields) -> Value {
        if !self.worktree || self.continues {
            return Value::Null;
        }
        let mut value = self
            .was
            .as_ref()
            .and_then(|was| was.worktree.as_object().cloned())
            .unwrap_or_default();
        if let Value::Object(known) = worktree_json(&fields.base_ref, self.from_origin) {
            value.extend(known);
        }
        Value::Object(value)
    }

    /// The form for `automation`, and its texts.
    pub(crate) fn of(automation: &Automation) -> (Self, Fields) {
        let mut draft = Self::new(automation.machine.clone());
        draft.id = Some(automation.id.clone());
        draft.trigger = automation.trigger;
        draft.continues = automation.continues;
        draft.agent.clone_from(&automation.agent);
        draft.access.clone_from(&automation.access);
        draft.config = automation.config.clone();
        draft.project.clone_from(&automation.project);
        draft.at_home = automation.project.is_none();
        draft.worktree = automation.worktree.is_object();
        draft.from_origin = automation.worktree["from_origin"] == true;
        draft.was = Some(Box::new(automation.clone()));
        let mut fields = Fields {
            every: "1".to_owned(),
            name: automation.name.clone(),
            thread: automation.thread.clone().unwrap_or_default(),
            model: automation.model.clone().unwrap_or_default(),
            prompt: automation.prompt.clone(),
            base_ref: automation.worktree["base_ref"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            ..Fields::default()
        };
        match automation.trigger {
            Trigger::Schedule if automation.config["kind"] == "daily" => {
                draft.days = [false; 7];
                for day in automation.config["days"].as_array().into_iter().flatten() {
                    if let Some(day) = day.as_u64().and_then(|day| usize::try_from(day).ok())
                        && day < 7
                    {
                        draft.days[day] = true;
                    }
                }
                automation.config["time"]
                    .as_str()
                    .unwrap_or_default()
                    .clone_into(&mut fields.time);
                automation.config["timezone"]
                    .as_str()
                    .unwrap_or_default()
                    .clone_into(&mut fields.timezone);
            }
            Trigger::Schedule if automation.config["kind"] == "interval" => {
                draft.interval = true;
                let every = automation.config["every_ms"].as_u64().unwrap_or_default();
                let (count, unit) = Unit::of(every);
                draft.unit = unit;
                fields.every = count.to_string();
            }
            Trigger::Schedule => draft.once = true,
            Trigger::Webhook => fields.events = strings(&automation.config["events"]).join(", "),
            Trigger::Issue => {}
        }
        (draft, fields)
    }

    fn check_common(&self, fields: &Fields) -> Result<(), Invalid> {
        let name = fields.name.trim();
        if name.is_empty() || utf16_len(name) > NAME_LIMIT {
            return Err(Invalid::at(
                Field::Name,
                tr!("Give it a name of up to 120 characters").to_string(),
            ));
        }
        if self.machine.is_empty() {
            return Err(Invalid::at(
                Field::Machine,
                tr!("Choose a machine").to_string(),
            ));
        }
        if utf16_len(&fields.prompt) > PROMPT_LIMIT {
            return Err(Invalid::at(
                Field::Prompt,
                tr!("The prompt is too long").to_string(),
            ));
        }
        if utf16_len(fields.model.trim()) > MODEL_LIMIT {
            return Err(Invalid::at(
                Field::Model,
                tr!("The model name is too long").to_string(),
            ));
        }
        if self.trigger != Trigger::Schedule && self.access == "full" {
            return Err(Invalid::at(
                Field::Access,
                tr!("Webhook and issue automations can't have full access; use edits or ask"),
            ));
        }
        if self.continues && self.trigger == Trigger::Issue {
            return Err(Invalid::at(
                Field::Thread,
                tr!("Issue automations start a new thread").to_string(),
            ));
        }
        if self.continues && !valid_thread(&fields.thread) {
            return Err(Invalid::at(
                Field::Thread,
                tr!("Enter the number of the thread to continue, or machine~number"),
            ));
        }
        if self.worktree && !self.continues && !self.worktree_allowed() {
            return Err(Invalid::at(
                Field::Project,
                tr!("Choose a project for the new worktree, or turn it off").to_string(),
            ));
        }
        let base = fields.base_ref.trim();
        if self.worktree && self.worktree_allowed() && !base.is_empty() && !valid_base_ref(base) {
            return Err(Invalid::at(
                Field::BaseRef,
                tr!("Enter the base as a branch, tag or commit, such as main").to_string(),
            ));
        }
        if !self.continues && self.trigger != Trigger::Issue && fields.prompt.trim().is_empty() {
            return Err(Invalid::at(
                Field::Prompt,
                tr!("Write the prompt the agent starts with").to_string(),
            ));
        }
        Ok(())
    }

    fn common_body(&self, fields: &Fields) -> serde_json::Map<String, Value> {
        let mut body = serde_json::Map::new();
        body.insert("name".into(), json!(fields.name.trim()));
        body.insert("machine".into(), json!(self.machine));
        body.insert(
            "destination".into(),
            json!(if self.continues { "continue" } else { "new" }),
        );
        if self.continues {
            body.insert("thread".into(), json!(fields.thread.trim()));
        }
        body.insert("agent".into(), json!(self.agent));
        let model = fields.model.trim();
        body.insert(
            "model".into(),
            if model.is_empty() {
                Value::Null
            } else {
                json!(model)
            },
        );
        body.insert("access".into(), json!(self.access));
        body.insert("prompt".into(), json!(fields.prompt));
        body
    }

    /// The trigger's config from the form; `None` when it isn't edited here.
    fn trigger_config(&self, fields: &Fields) -> Result<Option<Value>, Invalid> {
        match self.trigger {
            Trigger::Schedule if self.once => Ok(None),
            Trigger::Schedule if self.interval => {
                let every = fields
                    .every
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .and_then(|count| count.checked_mul(self.unit.millis()))
                    .ok_or_else(|| {
                        Invalid::at(Field::Every, tr!("Enter how often as a whole number"))
                    })?;
                if let Some(problem) = interval_problem(every) {
                    return Err(Invalid::at(Field::Every, problem));
                }
                // Without an anchor the cloud keeps the one it has.
                let mut config = self.same_kind("interval");
                config.remove("anchor");
                config.insert("kind".into(), json!("interval"));
                config.insert("every_ms".into(), json!(every));
                Ok(Some(Value::Object(config)))
            }
            Trigger::Schedule => {
                let time = fields.time.trim();
                if !valid_time(time) {
                    return Err(Invalid::at(
                        Field::Time,
                        tr!("Enter the time as HH:MM, such as 07:30"),
                    ));
                }
                let zone = fields.timezone.trim();
                if zone.is_empty() || zone.len() > ZONE_LIMIT {
                    return Err(Invalid::at(
                        Field::Timezone,
                        tr!("Enter a time zone, such as Asia/Jakarta"),
                    ));
                }
                let days: Vec<usize> = (0..7).filter(|day| self.days[*day]).collect();
                if days.is_empty() {
                    return Err(Invalid::at(Field::Days, tr!("Choose at least one day")));
                }
                let mut config = self.same_kind("daily");
                config.insert("kind".into(), json!("daily"));
                config.insert("time".into(), json!(time));
                config.insert("days".into(), json!(days));
                config.insert("timezone".into(), json!(zone));
                Ok(Some(Value::Object(config)))
            }
            Trigger::Webhook => {
                let events: Vec<String> = fields
                    .events
                    .split([',', ' ', '\n'])
                    .map(str::trim)
                    .filter(|event| !event.is_empty())
                    .map(str::to_owned)
                    .collect();
                if events.len() > EVENTS_LIMIT || events.iter().any(|e| e.len() > EVENT_LIMIT) {
                    return Err(Invalid::at(
                        Field::Events,
                        tr!("Up to 20 events of up to 64 characters each"),
                    ));
                }
                // The filters and delivery key the form doesn't show stay.
                let mut config = if self.config.is_object() {
                    self.config.clone()
                } else {
                    json!({})
                };
                config["events"] = json!(events);
                Ok(Some(config))
            }
            Trigger::Issue => Ok(None),
        }
    }

    /// The loaded config's settings, when it is of `kind`.
    fn same_kind(&self, kind: &str) -> serde_json::Map<String, Value> {
        self.config
            .as_object()
            .filter(|config| config.get("kind").and_then(Value::as_str) == Some(kind))
            .cloned()
            .unwrap_or_default()
    }

    /// The body of a new automation. Only schedules and webhooks can be made
    /// here: an issue trigger names a workspace, project, state and label.
    pub(crate) fn create_body(&self, fields: &Fields) -> Result<Value, Invalid> {
        if self.trigger == Trigger::Issue {
            return Err(Invalid::plain(tr!("Make issue automations on the web")));
        }
        self.check_common(fields)?;
        let config = self.trigger_config(fields)?.unwrap_or(Value::Null);
        let mut body = self.common_body(fields);
        body.insert("trigger".into(), json!(self.trigger.key()));
        body.insert("config".into(), config);
        if let Some(project) = self.project.as_ref().filter(|_| !self.continues) {
            body.insert("project".into(), json!(project));
        }
        let worktree = self.worktree_value(fields);
        if !worktree.is_null() {
            body.insert("worktree".into(), worktree);
        }
        Ok(Value::Object(body))
    }

    /// The body of a change: only what differs from the automation as it
    /// was loaded, so a change made elsewhere meanwhile isn't undone.
    pub(crate) fn update_body(&self, fields: &Fields) -> Result<Value, Invalid> {
        self.check_common(fields)?;
        let mut body = self.common_body(fields);
        let (was, was_fields) = match &self.was {
            Some(was) => Self::of(was),
            None => (Self::new(String::new()), Fields::default()),
        };
        let original = was.common_body(&was_fields);
        // A thread is named on a machine: it goes with a move.
        let moved = was.machine != self.machine;
        body.retain(|key, value| original.get(key) != Some(value) || (moved && key == "thread"));
        // A schedule left alone isn't sent, so nothing of it can be lost.
        let anchorless = |config: &Value| {
            let mut config = config.clone();
            if let Some(config) = config.as_object_mut() {
                config.remove("anchor");
            }
            config
        };
        if let Some(config) = self.trigger_config(fields)?
            && anchorless(&config) != anchorless(&self.config)
        {
            body.insert("config".into(), config);
        }
        // The same for the project and the worktree.
        if !self.continues && (moved || was.project != self.project) {
            body.insert("project".into(), json!(self.project));
        }
        let wanted = self.worktree_value(fields);
        let had = self.was.as_ref().map_or(&Value::Null, |was| &was.worktree);
        if wanted != *had {
            body.insert("worktree".into(), wanted);
        }
        Ok(Value::Object(body))
    }
}

fn valid_time(time: &str) -> bool {
    let bytes = time.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit)
        && time[..2].parse::<u8>().is_ok_and(|hour| hour < 24)
        && time[3..].parse::<u8>().is_ok_and(|minute| minute < 60)
}

/// A session number, alone or after `<machine>~`.
fn valid_thread(thread: &str) -> bool {
    let thread = thread.trim();
    let session = thread
        .rsplit_once('~')
        .map_or(thread, |(_, session)| session);
    !session.is_empty()
        && session.len() <= 20
        && !session.starts_with('0')
        && session.bytes().all(|byte| byte.is_ascii_digit())
        && thread.len() <= 100
}

/// The zone the computer is set to (`TZ`, then `/etc/localtime`), for a new
/// schedule; UTC when it can't tell.
pub(crate) fn local_timezone() -> String {
    let zone = |name: &str| {
        let name = name.trim().trim_start_matches(':');
        (!name.is_empty() && name.len() <= ZONE_LIMIT && name.contains('/'))
            .then(|| name.to_owned())
    };
    std::env::var("TZ")
        .ok()
        .and_then(|name| zone(&name))
        .or_else(|| {
            let link = std::fs::read_link("/etc/localtime").ok()?;
            let link = link.to_string_lossy();
            zone(link.split_once("zoneinfo/")?.1)
        })
        .unwrap_or_else(|| "UTC".to_owned())
}

/// A length as the cloud's zod `max` counts it: UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> Fields {
        Fields {
            name: " Morning check ".into(),
            prompt: "Look at the build".into(),
            time: "07:30".into(),
            timezone: "Asia/Jakarta".into(),
            ..Fields::default()
        }
    }

    fn draft() -> Draft {
        Draft::new("m1".into())
    }

    fn listed(trigger: &str, config: &Value) -> Automation {
        Automation::from_json(&json!({
            "id": "a1", "name": "Daily", "enabled": true, "trigger": trigger,
            "config": config, "machine": "m1", "destination": "new", "thread": null,
            "agent": "codex", "model": null, "access": "edits", "prompt": "Go",
            "next_run_at": 5, "last_run_at": null, "webhook_url": null, "last_run": null
        }))
        .unwrap()
    }

    #[test]
    fn a_schedule_is_made_with_the_shape_the_cloud_takes() {
        let body = draft().create_body(&fields()).unwrap();
        assert_eq!(
            body,
            json!({
                "name": "Morning check", "machine": "m1", "destination": "new",
                "agent": "claude", "model": null, "access": "ask",
                "prompt": "Look at the build", "trigger": "schedule",
                "config": {"kind": "daily", "time": "07:30", "days": [1,2,3,4,5],
                           "timezone": "Asia/Jakarta"}
            })
        );
    }

    #[test]
    fn the_forms_checks_mirror_the_clouds() {
        let bad = |change: &dyn Fn(&mut Draft, &mut Fields)| {
            let (mut d, mut f) = (draft(), fields());
            change(&mut d, &mut f);
            assert!(d.create_body(&f).is_err());
        };
        bad(&|_, f| f.name = "  ".into());
        bad(&|_, f| f.time = "7:30".into());
        bad(&|_, f| f.time = "24:00".into());
        bad(&|_, f| f.time = "07:60".into());
        bad(&|d, _| d.days = [false; 7]);
        bad(&|_, f| f.timezone = String::new());
        bad(&|d, _| d.machine = String::new());
        bad(&|_, f| f.prompt = "   ".into());
        bad(&|d, f| {
            d.continues = true;
            f.thread = "abc".into();
        });
        bad(&|d, _| {
            d.trigger = Trigger::Webhook;
            d.access = "full".into();
        });
        bad(&|d, _| d.trigger = Trigger::Issue);
        // A schedule may have full access; continuing a thread needs no prompt.
        let (mut d, mut f) = (draft(), fields());
        d.access = "full".into();
        d.continues = true;
        f.thread = "m1~42".into();
        f.prompt = String::new();
        let body = d.create_body(&f).unwrap();
        assert_eq!(body["thread"], "m1~42");
        assert_eq!(body["destination"], "continue");
    }

    #[test]
    fn a_webhook_keeps_the_filters_the_form_does_not_show() {
        let existing = listed(
            "webhook",
            &json!({"events": ["push"], "filters": [{"path": "a.b", "equals": "x"}], "dedupe_path": "id"}),
        );
        let (draft, mut fields) = Draft::of(&existing);
        assert_eq!(fields.events, "push");
        fields.events = "push, pull_request issues".into();
        let body = draft.update_body(&fields).unwrap();
        assert_eq!(
            body["config"],
            json!({"events": ["push", "pull_request", "issues"],
                   "filters": [{"path": "a.b", "equals": "x"}], "dedupe_path": "id"})
        );
        // Nothing else was touched, so nothing else is sent.
        assert_eq!(body.as_object().map(serde_json::Map::len), Some(1));
        // A new webhook starts with the events typed.
        let mut fresh = Draft::new("m1".into());
        fresh.trigger = Trigger::Webhook;
        let mut texts = fields.clone();
        texts.events = String::new();
        assert_eq!(
            fresh.create_body(&texts).unwrap()["config"],
            json!({"events": []})
        );
    }

    #[test]
    fn editing_an_issue_or_one_time_automation_sends_no_trigger_config() {
        let issue = listed("issue", &json!({"label_id": "l", "state_id": "s"}));
        let (draft, fields) = Draft::of(&issue);
        let body = draft.update_body(&fields).unwrap();
        assert_eq!(body, json!({}));
        let once = listed(
            "schedule",
            &json!({"kind": "once", "at": 1_900_000_000_000_i64}),
        );
        let (draft, fields) = Draft::of(&once);
        assert!(draft.once);
        assert!(draft.update_body(&fields).unwrap().get("config").is_none());
    }

    #[test]
    fn an_edit_sends_only_what_changed_and_keeps_what_it_does_not_know() {
        let mut existing = listed(
            "schedule",
            &json!({"kind": "interval", "every_ms": 7_200_000, "anchor": 1_000, "jitter": 5}),
        );
        existing.project = Some("p1".into());
        existing.worktree = json!({"base_ref": "main", "from_origin": true, "keep": 3});
        let (mut draft, mut fields) = Draft::of(&existing);
        draft.at_home = false;
        assert_eq!((fields.every.as_str(), draft.unit), ("2", Unit::Hours));
        let body = draft.update_body(&fields).unwrap();
        assert!(
            ["config", "project", "worktree"]
                .iter()
                .all(|key| body.get(key).is_none())
        );

        fields.every = "3".into();
        fields.base_ref = "develop".into();
        let body = draft.update_body(&fields).unwrap();
        // The anchor stays the cloud's; unknown settings stay.
        assert_eq!(
            body["config"],
            json!({"kind": "interval", "every_ms": 10_800_000, "jitter": 5})
        );
        assert_eq!(
            body["worktree"],
            json!({"base_ref": "develop", "from_origin": true, "keep": 3})
        );
        // Another machine needs its project chosen: it is never dropped unseen.
        draft.machine = "m2".into();
        draft.project = None;
        draft.at_home = true;
        assert!(draft.update_body(&fields).is_err());
        // Sent to an existing thread, it is cleared by name.
        draft.continues = true;
        fields.thread = "4".into();
        assert_eq!(draft.update_body(&fields).unwrap()["worktree"], Value::Null);
    }

    #[test]
    fn intervals_and_base_refs_follow_the_clouds_limits() {
        assert_eq!(interval_problem(5 * 60_000), None);
        assert!(interval_problem(4 * 60_000).is_some());
        assert!(interval_problem(90_000).is_some());
        assert!(interval_problem(31 * 86_400_000).is_some());
        assert_eq!(every(43_200_000), "every 12 hours");
        assert_eq!(every(5_400_000), "every 90 minutes");
        for good in ["main", "origin/main", "v1.2", "0abc123"] {
            assert!(valid_base_ref(good), "{good}");
        }
        for bad in [
            "", "-x", "a..b", "a//b", "a/", "a.", "a.lock", "a b", "a@{1}", "a;rm",
        ] {
            assert!(!valid_base_ref(bad), "{bad}");
        }
    }

    #[test]
    fn editing_a_daily_schedule_loads_its_days_and_time() {
        let daily = listed(
            "schedule",
            &json!({"kind": "daily", "time": "09:00", "days": [0, 6], "timezone": "UTC"}),
        );
        let (draft, fields) = Draft::of(&daily);
        assert_eq!(draft.days, [true, false, false, false, false, false, true]);
        assert_eq!(
            (fields.time.as_str(), fields.timezone.as_str()),
            ("09:00", "UTC")
        );
        assert!(draft.update_body(&fields).unwrap().get("config").is_none());
        let changed = Fields {
            time: "10:00".into(),
            ..fields
        };
        assert_eq!(
            draft.update_body(&changed).unwrap()["config"]["days"],
            json!([0, 6])
        );
    }

    #[test]
    fn trigger_summaries_read_in_words() {
        let weekdays = listed(
            "schedule",
            &json!({"kind": "daily", "time": "09:00", "days": [1,2,3,4,5], "timezone": "UTC"}),
        );
        assert_eq!(weekdays.trigger_summary(), "09:00 weekdays (UTC)");
        let some = listed(
            "schedule",
            &json!({"kind": "daily", "time": "09:00", "days": [1, 3], "timezone": "UTC"}),
        );
        assert_eq!(some.trigger_summary(), "09:00 Mon, Wed (UTC)");
        assert_eq!(
            listed("webhook", &json!({"events": []})).trigger_summary(),
            "Webhook, any event"
        );
        assert_eq!(
            listed("webhook", &json!({"events": ["push", "issues"]})).trigger_summary(),
            "Webhook: push, issues"
        );
    }

    #[test]
    fn a_runs_thread_names_its_session() {
        let run = |thread: Option<&str>| {
            Run::from_json(&json!({"source": "manual", "status": "started", "thread": thread, "created_at": 1}))
                .unwrap()
        };
        assert_eq!(run(Some("m1~42")).session(), Some(42));
        assert_eq!(run(Some("42")).session(), Some(42));
        assert_eq!(run(Some("m1~x")).session(), None);
        assert_eq!(run(None).session(), None);
    }

    #[test]
    fn unreadable_entries_are_skipped_not_fatal() {
        let reply = json!({"automations": [
            {"id": "a", "name": "ok", "trigger": "schedule", "config": {}},
            {"id": "b", "name": "new trigger kind", "trigger": "carrier-pigeon"},
            42
        ]});
        assert_eq!(Automation::list_from_json(&reply).len(), 1);
        assert!(Automation::list_from_json(&json!({})).is_empty());
    }

    #[test]
    fn a_form_error_names_the_field_it_is_about() {
        let mut texts = fields();
        texts.name = " ".into();
        let invalid = draft().create_body(&texts).unwrap_err();
        assert_eq!(invalid.field, Some(Field::Name));
        let mut texts = fields();
        let mut worktree = draft();
        worktree.project = Some("p".into());
        worktree.at_home = false;
        worktree.worktree = true;
        texts.base_ref = "no spaces allowed".into();
        let invalid = worktree.create_body(&texts).unwrap_err();
        assert_eq!(invalid.field, Some(Field::BaseRef));
        assert!(!invalid.text.is_empty());
    }
}
