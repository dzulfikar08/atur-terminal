//! Automations as the cloud sends them, and the form that makes or changes
//! one. The rules mirror the cloud's (`services/automations.ts`), which stays
//! the judge: these checks only save a round trip.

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
#[derive(Clone, Debug, PartialEq)]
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
            .map(|list| list.iter().filter_map(Self::from_json).collect())
            .unwrap_or_default()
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
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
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

fn schedule_summary(config: &Value) -> String {
    if config["kind"] == "once" {
        return tr!("Once").to_string();
    }
    let days: Vec<usize> = config["days"]
        .as_array()
        .map(|days| {
            days.iter()
                .filter_map(|day| usize::try_from(day.as_u64()?).ok())
                .collect()
        })
        .unwrap_or_default();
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

/// A machine the user connected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Machine {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) online: bool,
}

impl Machine {
    pub(crate) fn list_from_json(reply: &Value) -> Vec<Self> {
        reply["machines"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|machine| {
                        Some(Self {
                            id: machine["id"].as_str()?.to_owned(),
                            name: machine["name"].as_str()?.to_owned(),
                            online: machine["online"].as_bool().unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// What the form holds. Texts stay texts until [`Draft::create_body`] or
/// [`Draft::update_body`] checks them.
#[derive(Clone, Debug, Eq, PartialEq)]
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
    /// A one-time schedule can only be changed on the web.
    pub(crate) once: bool,
    pub(crate) config: Value,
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
        }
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
        let mut fields = Fields {
            name: automation.name.clone(),
            thread: automation.thread.clone().unwrap_or_default(),
            model: automation.model.clone().unwrap_or_default(),
            prompt: automation.prompt.clone(),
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
            Trigger::Schedule => draft.once = true,
            Trigger::Webhook => fields.events = strings(&automation.config["events"]).join(", "),
            Trigger::Issue => {}
        }
        (draft, fields)
    }

    fn check_common(&self, fields: &Fields) -> Result<(), String> {
        let name = fields.name.trim();
        if name.is_empty() || utf16_len(name) > NAME_LIMIT {
            return Err(tr!("Give it a name of up to 120 characters").to_string());
        }
        if self.machine.is_empty() {
            return Err(tr!("Choose a machine").to_string());
        }
        if utf16_len(&fields.prompt) > PROMPT_LIMIT {
            return Err(tr!("The prompt is too long").to_string());
        }
        if utf16_len(fields.model.trim()) > MODEL_LIMIT {
            return Err(tr!("The model name is too long").to_string());
        }
        if self.trigger != Trigger::Schedule && self.access == "full" {
            return Err(tr!(
                "Webhook and issue automations can't have full access; use edits or ask"
            )
            .to_string());
        }
        if self.continues && self.trigger == Trigger::Issue {
            return Err(tr!("Issue automations start a new thread").to_string());
        }
        if self.continues && !valid_thread(&fields.thread) {
            return Err(
                tr!("Enter the number of the thread to continue, or machine~number").to_string(),
            );
        }
        if !self.continues && self.trigger != Trigger::Issue && fields.prompt.trim().is_empty() {
            return Err(tr!("Write the prompt the agent starts with").to_string());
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
    fn trigger_config(&self, fields: &Fields) -> Result<Option<Value>, String> {
        match self.trigger {
            Trigger::Schedule if self.once => Ok(None),
            Trigger::Schedule => {
                let time = fields.time.trim();
                if !valid_time(time) {
                    return Err(tr!("Enter the time as HH:MM, such as 07:30").to_string());
                }
                let zone = fields.timezone.trim();
                if zone.is_empty() || zone.len() > ZONE_LIMIT {
                    return Err(tr!("Enter a time zone, such as Asia/Jakarta").to_string());
                }
                let days: Vec<usize> = (0..7).filter(|day| self.days[*day]).collect();
                if days.is_empty() {
                    return Err(tr!("Choose at least one day").to_string());
                }
                Ok(Some(
                    json!({ "kind": "daily", "time": time, "days": days, "timezone": zone }),
                ))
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
                    return Err(tr!("Up to 20 events of up to 64 characters each").to_string());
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

    /// The body of a new automation. Only schedules and webhooks can be made
    /// here: an issue trigger names a workspace, project, state and label.
    pub(crate) fn create_body(&self, fields: &Fields) -> Result<Value, String> {
        if self.trigger == Trigger::Issue {
            return Err(tr!("Make issue automations on the web").to_string());
        }
        self.check_common(fields)?;
        let config = self.trigger_config(fields)?.unwrap_or(Value::Null);
        let mut body = self.common_body(fields);
        body.insert("trigger".into(), json!(self.trigger.key()));
        body.insert("config".into(), config);
        Ok(Value::Object(body))
    }

    /// The body of a change: the common fields, and the trigger's when it is
    /// edited here.
    pub(crate) fn update_body(&self, fields: &Fields) -> Result<Value, String> {
        self.check_common(fields)?;
        let mut body = self.common_body(fields);
        if let Some(config) = self.trigger_config(fields)? {
            body.insert("config".into(), config);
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
        assert_eq!(body["access"], "edits");
        assert_eq!(body["agent"], "codex");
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
        assert!(body.get("config").is_none());
        assert_eq!(body["destination"], "new");
        let once = listed(
            "schedule",
            &json!({"kind": "once", "at": 1_900_000_000_000_i64}),
        );
        let (draft, fields) = Draft::of(&once);
        assert!(draft.once);
        assert!(draft.update_body(&fields).unwrap().get("config").is_none());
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
        assert_eq!(
            draft.update_body(&fields).unwrap()["config"]["days"],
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
}
