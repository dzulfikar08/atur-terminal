use std::io::{Read, Write};
use std::net::TcpListener;
use std::num::NonZeroU64;

use muxy_protocol::SessionId;

use super::*;
use crate::cloud::account::Account;

const NOW: u64 = 1_800_000_000_000;

fn task() -> ScheduledTask {
    ScheduledTask {
        source: "t1".into(),
        title: "Morning check".into(),
        prompt: "Look at the build".into(),
        enabled: true,
        schedule: "fixed_time".into(),
        time: "8:30".into(),
        days: vec![1, 3],
        timezone: Some("Asia/Jakarta".into()),
        thread_mode: "new_thread".into(),
        workspace: "root".into(),
        driver: "claudeAgent".into(),
        agent: Some(AgentProvider::Claude),
        model: Some("some-model".into()),
        access: "full-access".into(),
        project: "demo".into(),
        atur_project: Some(ProjectId::from_u128(7)),
        ..ScheduledTask::default()
    }
}

#[test]
fn a_plain_task_keeps_everything_and_starts_paused() {
    let assessed = assess(&task(), NOW);
    assert!(assessed.blocked.is_empty() && assessed.differs.is_empty());
    assert_eq!(
        assessed.body.unwrap(),
        json!({
            "name": "Morning check", "enabled": false, "trigger": "schedule",
            "config": {"kind": "daily", "time": "08:30", "days": [1, 3],
                       "timezone": "Asia/Jakarta"},
            "destination": "new", "agent": "claude", "model": "some-model",
            "access": "full", "prompt": "Look at the build",
            "project": "00000000000000000000000000000007",
        })
    );
    let every_day = assess(
        &ScheduledTask {
            days: Vec::new(),
            ..task()
        },
        NOW,
    );
    assert_eq!(
        every_day.body.unwrap()["config"]["days"],
        json!([0, 1, 2, 3, 4, 5, 6])
    );
}

/// Nothing an automation can't hold is dropped without a word.
#[test]
fn what_cannot_be_kept_blocks_or_is_said() {
    let blocked = |change: &dyn Fn(&mut ScheduledTask)| {
        let mut changed = task();
        change(&mut changed);
        let assessed = assess(&changed, NOW);
        assert_eq!(assessed.blocked.len(), 1, "{:?}", assessed.blocked);
        assert!(assessed.body.is_none());
    };
    blocked(&|t| t.gate = true);
    blocked(&|t| t.plan = true);
    blocked(&|t| t.schedule = "interval".into());
    blocked(&|t| t.schedule = "webhook".into());
    blocked(&|t| t.schedule = "lunar".into());
    blocked(&|t| {
        t.schedule = "once".into();
        t.at = Some(NOW - 1);
    });
    blocked(&|t| t.timezone = None);
    blocked(&|t| t.atur_project = None);
    blocked(&|t| t.bad_days = true);
    blocked(&|t| t.unknown = vec!["everyOtherWeek".into()]);
    blocked(&|t| {
        t.driver = "acpRegistry".into();
        t.agent = None;
    });
    blocked(&|t| t.thread_mode = "continue".into());
    blocked(&|t| t.prompt = "x".repeat(32_001));
    blocked(&|t| t.access = "root".into());
    blocked(&|t| t.workspace = "cloud".into());

    let differs = |change: &dyn Fn(&mut ScheduledTask)| {
        let mut changed = task();
        change(&mut changed);
        let assessed = assess(&changed, NOW);
        assert_eq!(assessed.differs.len(), 1, "{:?}", assessed.differs);
        assert!(assessed.body.is_some());
    };
    differs(&|t| t.options = vec!["effort=high".into()]);
    differs(&|t| t.steers = true);
    differs(&|t| t.own_config = Some("/home/dev/.claude-work".into()));
    differs(&|t| t.access = "auto".into());
}

#[test]
fn a_bound_task_posts_to_the_imported_thread() {
    let assessed = assess(
        &ScheduledTask {
            thread_mode: "continue".into(),
            thread: Some(SessionId::from(NonZeroU64::new(42).unwrap())),
            atur_project: None,
            workspace: "worktree".into(),
            ..task()
        },
        NOW,
    );
    let body = assessed.body.unwrap();
    assert_eq!(body["destination"], "continue");
    assert_eq!(body["thread"], "42");
    assert!(body.get("project").is_none());
    assert_eq!(assessed.differs.len(), 1);
    assert_eq!(assessed.warning, None);
}

#[test]
fn a_lost_worktree_is_warned_about_and_left_out_of_select_all() {
    let warned = |access: &str| {
        let assessed = assess(
            &ScheduledTask {
                workspace: "existing_worktree".into(),
                access: access.into(),
                ..task()
            },
            NOW,
        );
        assert!(!picked_by_select_all(&assessed));
        assert!(assessed.body.as_ref().unwrap().get("worktree").is_none());
        assessed.warning.unwrap()
    };
    assert_eq!(
        warned("full-access"),
        "Runs with full access in the project's main folder, not in its worktree"
    );
    assert!(!warned("approval-required").contains("full access"));
    assert!(picked_by_select_all(&assess(&task(), NOW)));
}

#[test]
fn a_new_worktree_each_run_comes_over_and_is_not_warned_about() {
    let assessed = assess(&worktree_task(), NOW);
    assert!(picked_by_select_all(&assessed));
    assert_eq!(assessed.warning, None);
    assert_eq!(
        assessed.body.unwrap()["worktree"],
        json!({"base_ref": "origin/main", "from_origin": true})
    );
    // Only the folder differs, until there is more to say.
    assert_eq!(assessed.differs.len(), 1);
    let fresh = assess(
        &ScheduledTask {
            thread_mode: "fresh_session".into(),
            setup_script: true,
            base_ref: None,
            ..worktree_task()
        },
        NOW,
    );
    assert_eq!(fresh.differs.len(), 5, "{:?}", fresh.differs);
    assert_eq!(fresh.body.unwrap()["worktree"]["base_ref"], Value::Null);
    for blocked in [
        ScheduledTask {
            base_ref: Some("-x".into()),
            ..worktree_task()
        },
        ScheduledTask {
            home_project: true,
            ..worktree_task()
        },
    ] {
        assert!(assess(&blocked, NOW).body.is_none());
    }
}

#[test]
fn an_interval_keeps_its_period_and_times_within_the_clouds_limits() {
    let assessed = assess(&interval_task(43_200_000), NOW);
    assert_eq!(assessed.schedule, "every 12 hours");
    assert!(assessed.differs.is_empty());
    assert_eq!(
        assessed.body.unwrap()["config"],
        json!({"kind": "interval", "every_ms": 43_200_000, "anchor": NOW + 5})
    );
    for period in [60_000, 90_000 * 7, 31 * 86_400_000] {
        assert!(
            assess(&interval_task(period), NOW).body.is_none(),
            "{period}"
        );
    }
    let unsaid = assess(
        &ScheduledTask {
            at: None,
            ..interval_task(300_000)
        },
        NOW,
    );
    assert!(unsaid.body.unwrap()["config"].get("anchor").is_none());
    assert_eq!(unsaid.differs.len(), 1);
}

#[test]
fn a_bigger_project_is_named_and_a_cut_name_is_trimmed() {
    let outer = assess(
        &ScheduledTask {
            atur_project: None,
            folder: "/dev/outer/inner".into(),
            outer: Some("/dev/outer".into()),
            ..task()
        },
        NOW,
    );
    assert!(outer.blocked[0].contains("/dev/outer/inner"));
    assert!(outer.blocked[0].contains("project /dev/outer;"));
    let long = assess(
        &ScheduledTask {
            title: format!("{} tail", "x".repeat(119)),
            ..task()
        },
        NOW,
    );
    assert_eq!(long.body.unwrap()["name"], "x".repeat(119));
}

#[test]
fn a_time_reads_in_utc() {
    assert_eq!(date_time(0), "1970-01-01 00:00");
    assert_eq!(date_time(951_825_600_000), "2000-02-29 12:00");
}

#[test]
fn the_machine_is_the_one_with_this_servers_projects() {
    let reply = json!({"machines": [
        {"machine": "other", "name": "Box", "projects": [{"id": "ff"}]},
        {"machine": "here", "name": "Mac",
         "projects": [{"id": "00000000000000000000000000000007"}]},
    ]});
    assert_eq!(
        machine_of(&reply, &[ProjectId::from_u128(7)]),
        Some(("here".into(), "Mac".into()))
    );
    assert_eq!(machine_of(&reply, &[ProjectId::from_u128(8)]), None);
}

fn chosen(source: &str, task: &ScheduledTask) -> Chosen {
    let assessed = assess(task, NOW);
    Chosen {
        source: source.to_owned(),
        body: assessed.body.unwrap(),
        wants_worktree: assessed.wants_worktree,
        differs: assessed.differs,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Age {
    /// Before worktrees and intervals: ignores the one, fails on the other.
    Old,
    Current,
    /// Says it has them, then drops the worktree.
    Forgetful,
}

/// A cloud that keeps the automations it is given; `requests` gets each
/// request line and body.
fn cloud(age: Age, requests: std::sync::mpsc::Sender<(String, String)>) -> Api {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        let mut automations: Vec<Value> = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (line, body) = read_request(&mut stream);
            let (status, reply) = answer(age, &mut automations, &line, &body);
            let _ = requests.send((line, body));
            let reply = reply.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    Api::new(
        base,
        &Account {
            token: "tok".into(),
            email: String::new(),
        },
    )
}

fn read_request(stream: &mut std::net::TcpStream) -> (String, String) {
    let mut seen = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let count = stream.read(&mut chunk).unwrap();
        seen.extend_from_slice(&chunk[..count]);
        let text = String::from_utf8_lossy(&seen).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if body.len() >= length || count == 0 {
            return (head.lines().next().unwrap().to_owned(), body.to_owned());
        }
    }
}

fn answer(age: Age, automations: &mut Vec<Value>, line: &str, body: &str) -> (&'static str, Value) {
    let ok = "200 OK";
    if line.starts_with("GET ") {
        let mut reply = json!({ "automations": automations });
        if age != Age::Old {
            reply["features"] = json!(["interval", "worktree"]);
        }
        return (ok, reply);
    }
    let mut sent: Value = serde_json::from_str(body).unwrap();
    if age != Age::Current
        && let Some(sent) = sent.as_object_mut()
    {
        sent.remove("worktree");
    }
    if line.starts_with("PATCH ") {
        let id = line.split(['/', ' ']).nth(5).unwrap().to_owned();
        let found = automations
            .iter_mut()
            .find(|automation| automation["id"] == id.as_str())
            .unwrap();
        if found["name"] == "stays on" {
            return ("500 Internal Server Error", json!({ "error": "no" }));
        }
        for (key, value) in sent.as_object().unwrap() {
            found[key] = value.clone();
        }
        return (ok, json!({ "automation": found }));
    }
    if sent["config"]["kind"] == "interval" && age == Age::Old {
        return ("500 Internal Server Error", json!({ "error": "boom" }));
    }
    sent["id"] = json!(format!("a{}", automations.len() + 1));
    sent["thread"] = Value::Null;
    if age != Age::Old && sent.get("worktree").is_none() {
        sent["worktree"] = Value::Null;
    }
    if sent["name"] == "stays on" {
        sent["enabled"] = json!(true);
    }
    automations.push(sent.clone());
    (ok, json!({ "automation": sent }))
}

fn worktree_task() -> ScheduledTask {
    ScheduledTask {
        workspace: "worktree".into(),
        base_ref: Some("origin/main".into()),
        from_origin: true,
        ..task()
    }
}

fn interval_task(every_ms: u64) -> ScheduledTask {
    ScheduledTask {
        title: "Every so often".into(),
        schedule: "interval".into(),
        every_ms,
        at: Some(NOW + 5),
        ..task()
    }
}

/// The automations made.
fn made(requests: &std::sync::mpsc::Receiver<(String, String)>) -> Vec<Value> {
    requests
        .try_iter()
        .filter(|(line, _)| line.starts_with("POST "))
        .map(|(_, body)| serde_json::from_str::<Value>(&body).unwrap())
        .collect()
}

#[test]
fn importing_twice_makes_one_paused_automation() {
    let (sender, requests) = std::sync::mpsc::channel();
    let api = cloud(Age::Current, sender);
    let folder = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(folder.path().join(LEDGER));
    let tasks = [chosen("t1", &task())];

    let first = import(&api, &ledger, "m1", &tasks).unwrap();
    assert_eq!(first, [("t1".to_owned(), Outcome::Created)]);
    let posted = made(&requests);
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["enabled"], false);
    assert_eq!(posted[0]["machine"], "m1");

    // Again, and once more without the ledger, as after a lost reply.
    for ledger in [ledger, Ledger::new(folder.path().join("empty.json"))] {
        let again = import(&api, &ledger, "m1", &tasks).unwrap();
        assert_eq!(again, [("t1".to_owned(), Outcome::Existed)]);
        assert_eq!(ledger.load().unwrap()["t1"].automation, "a1");
    }
    assert!(
        requests
            .try_iter()
            .all(|(line, _)| line.starts_with("GET "))
    );
}

#[test]
fn a_failed_pause_is_told_and_the_rest_still_come_with_their_differences() {
    let (sender, _requests) = std::sync::mpsc::channel();
    let api = cloud(Age::Current, sender);
    let folder = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(folder.path().join(LEDGER));
    let tasks = [
        chosen(
            "t1",
            &ScheduledTask {
                title: "stays on".into(),
                ..task()
            },
        ),
        chosen(
            "t2",
            &ScheduledTask {
                workspace: "existing_worktree".into(),
                steers: true,
                ..task()
            },
        ),
    ];
    let outcomes = import(&api, &ledger, "m1", &tasks).unwrap();
    assert_eq!(
        outcomes[0].1,
        Outcome::Unpaused {
            automation: "a1".into(),
            error: "no".into()
        }
    );
    assert_eq!(outcomes[1].1, Outcome::Created);
    let kept = ledger.load().unwrap();
    assert_eq!(kept["t1"].automation, "a1");
    assert!(kept["t2"].wants_worktree);
    assert_eq!(kept["t2"].differs, tasks[1].differs);
    assert!(!kept["t2"].differs.is_empty());
    // Importing again keeps them.
    import(&api, &ledger, "m1", &tasks).unwrap();
    assert_eq!(ledger.load().unwrap(), kept);

    // A record that can't be read is left alone, and nothing is made.
    let broken = folder.path().join("broken.json");
    fs::write(&broken, "not json").unwrap();
    assert!(import(&api, &Ledger::new(&broken), "m1", &tasks).is_err());
    assert_eq!(fs::read(&broken).unwrap(), b"not json");
}

#[test]
fn an_older_cloud_gets_nothing_it_would_run_wrongly() {
    let (sender, requests) = std::sync::mpsc::channel();
    let api = cloud(Age::Old, sender);
    assert_eq!(
        Features::from_list(&api.automations().unwrap()),
        Features::default()
    );
    let folder = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(folder.path().join(LEDGER));
    let tasks = [
        chosen("t1", &worktree_task()),
        chosen("t2", &interval_task(43_200_000)),
        chosen(
            "t3",
            &ScheduledTask {
                title: "Plain".into(),
                ..task()
            },
        ),
    ];
    let outcomes = import(&api, &ledger, "m1", &tasks).unwrap();
    assert_eq!(outcomes[0].1, Outcome::Failed(not_yet()));
    assert_eq!(outcomes[1].1, Outcome::Failed(not_yet()));
    assert_eq!(outcomes[2].1, Outcome::Created);
    let made = made(&requests);
    assert_eq!(made.len(), 1);
    assert_eq!(made[0]["name"], "Plain");
}

#[test]
fn a_dropped_worktree_is_paused_reported_and_kept_as_a_warning() {
    let (sender, requests) = std::sync::mpsc::channel();
    let api = cloud(Age::Forgetful, sender);
    let folder = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(folder.path().join(LEDGER));
    let tasks = [chosen("t1", &worktree_task())];
    let outcomes = import(&api, &ledger, "m1", &tasks).unwrap();
    assert!(matches!(
        &outcomes[0].1,
        Outcome::NotKept { automation, error: None, .. } if automation == "a1"
    ));
    let patches: Vec<String> = requests
        .try_iter()
        .filter(|(line, _)| line.starts_with("PATCH "))
        .map(|(_, body)| body)
        .collect();
    assert_eq!(patches, [r#"{"enabled":false}"#]);
    let entry = &ledger.load().unwrap()["t1"];
    assert!(entry.wants_worktree);
}

#[test]
fn an_automation_without_its_worktree_is_said_and_only_changed_when_asked() {
    let (sender, requests) = std::sync::mpsc::channel();
    let api = cloud(Age::Current, sender);
    let folder = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(folder.path().join(LEDGER));
    // Imported before there was a worktree to give it.
    let before = chosen(
        "t1",
        &ScheduledTask {
            workspace: "root".into(),
            ..worktree_task()
        },
    );
    import(&api, &ledger, "m1", &[before]).unwrap();
    let task = chosen("t1", &worktree_task());
    let outcomes = import(&api, &ledger, "m1", std::slice::from_ref(&task)).unwrap();
    assert_eq!(outcomes[0].1, Outcome::Existed);
    let listed = api.automations().unwrap();
    assert!(lacks_worktree(&listed, "a1", &task.body));
    assert!(ledger.load().unwrap()["t1"].wants_worktree);
    assert!(
        requests
            .try_iter()
            .all(|(line, _)| !line.starts_with("PATCH "))
    );

    assert_eq!(add_worktree(&api, &ledger, &task, "a1"), Ok(None));
    let patches: Vec<Value> = requests
        .try_iter()
        .filter(|(line, _)| line.starts_with("PATCH "))
        .map(|(_, body)| serde_json::from_str(&body).unwrap())
        .collect();
    assert_eq!(patches, [json!({ "worktree": task.body["worktree"] })]);
    assert!(!lacks_worktree(
        &api.automations().unwrap(),
        "a1",
        &task.body
    ));
    let with = Automation::from_json(&api.automations().unwrap()["automations"][0]).unwrap();
    assert_eq!(ledger.load().unwrap()["t1"].warning_for(&with), None);
}

/// The warning comes from the automation as it is, so turning the worktree
/// off on the web or phone brings it back.
#[test]
fn a_task_that_used_a_worktree_is_warned_about_whenever_its_automation_has_none() {
    let entry = Entry {
        automation: "a1".into(),
        wants_worktree: true,
        ..Entry::default()
    };
    let listed = |worktree: Value| {
        Automation::from_json(&json!({
            "id": "a1", "name": "n", "trigger": "schedule", "access": "full",
            "worktree": worktree,
        }))
        .unwrap()
    };
    assert_eq!(entry.warning_for(&listed(json!({"base_ref": null}))), None);
    assert!(
        entry
            .warning_for(&listed(Value::Null))
            .unwrap()
            .contains("full access")
    );
}

#[test]
fn an_unknown_workspace_is_refused_and_a_daily_fresh_session_says_it_will_not_wait() {
    let unknown = assess(
        &ScheduledTask {
            workspace: "cloud".into(),
            ..task()
        },
        NOW,
    );
    assert!(unknown.body.is_none());
    let fresh = assess(
        &ScheduledTask {
            thread_mode: "fresh_session".into(),
            ..task()
        },
        NOW,
    );
    assert!(
        fresh
            .differs
            .iter()
            .any(|line| line.contains("waits for the previous run"))
    );
}
