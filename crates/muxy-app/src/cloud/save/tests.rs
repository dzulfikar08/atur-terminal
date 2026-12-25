use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use super::*;
use crate::cloud::account::Account;
use crate::cloud::automation::Draft;

/// A cloud that answers each request with what `answer` says, and keeps the
/// request lines and bodies.
fn cloud(
    answer: impl Fn(&str, &str) -> (&'static str, Value) + Send + 'static,
) -> (Api, mpsc::Receiver<(String, String)>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let (sender, requests) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 1024];
            let (line, body) = loop {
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
                    break (head.lines().next().unwrap().to_owned(), body.to_owned());
                }
            };
            let (status, reply) = answer(&line, &body);
            let _ = sender.send((line, body));
            let reply = reply.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    let account = Account {
        token: "tok".into(),
        email: String::new(),
    };
    (Api::new(base, &account), requests)
}

fn automation(change: &Value) -> Value {
    let mut automation = json!({
        "id": "a1", "name": "Nightly", "enabled": true, "trigger": "schedule",
        "config": {"kind": "daily", "time": "09:00", "days": [1], "timezone": "UTC"},
        "machine": "m1", "destination": "new", "thread": null, "project": "p1",
        "worktree": null, "agent": "claude", "model": null, "access": "full",
        "prompt": "Go",
    });
    for (key, value) in change.as_object().unwrap() {
        automation[key] = value.clone();
    }
    automation
}

fn writes(requests: &mpsc::Receiver<(String, String)>) -> Vec<(String, Value)> {
    requests
        .try_iter()
        .filter(|(line, _)| !line.starts_with("GET "))
        .map(|(line, body)| (line, serde_json::from_str(&body).unwrap()))
        .collect()
}

/// An unread list is not a cloud without the features: nothing is written
/// and the error is what is told.
#[test]
fn a_failed_support_check_is_an_error_and_a_missing_field_is_no_support() {
    let body = json!({"worktree": {"base_ref": null, "from_origin": false}});
    for status in ["429 Too Many Requests", "500 Internal Server Error"] {
        let (api, requests) = cloud(move |_, _| (status, json!({"error": "try later"})));
        assert_eq!(
            save(&api, None, &body),
            Err(ApiError::Failed("try later".into()))
        );
        assert!(writes(&requests).is_empty());
    }
    let offline = Api::new(
        "http://localhost:9",
        &Account {
            token: "tok".into(),
            email: String::new(),
        },
    );
    assert!(matches!(
        save(&offline, None, &body),
        Err(ApiError::Failed(message)) if !message.contains("doesn't have")
    ));
    let (api, requests) = cloud(|_, _| ("200 OK", json!({"automations": []})));
    assert!(matches!(
        save(&api, None, &body),
        Err(ApiError::Failed(message)) if message.contains("doesn't have")
    ));
    assert!(writes(&requests).is_empty());
    assert_eq!(
        Features::from_list(&json!({"features": ["interval"]})),
        Features {
            interval: true,
            worktree: false
        }
    );
}

#[test]
fn an_edit_never_overwrites_a_change_made_elsewhere() {
    // The web lowered the access and moved the project after the form opened.
    let was = Automation::from_json(&automation(&json!({}))).unwrap();
    let (api, requests) = cloud(|_, _| {
        let now = automation(&json!({"access": "ask", "project": "p2"}));
        ("200 OK", json!({ "automation": now }))
    });
    let (draft, mut fields) = Draft::of(&was);
    fields.prompt = "Go now".into();
    let body = draft.update_body(&fields).unwrap();
    assert_eq!(body, json!({"prompt": "Go now"}));
    assert!(matches!(
        save(&api, Some(&was), &body),
        Ok(Saved::Done { problem: None, .. })
    ));
    assert_eq!(writes(&requests)[0].1, body);

    for body in [
        json!({"access": "edits"}),
        json!({"machine": "m2", "project": "p9"}),
        json!({"worktree": {"base_ref": null, "from_origin": false}}),
    ] {
        let (api, requests) = cloud(|_, _| {
            let now = automation(&json!({"access": "ask", "project": "p2"}));
            (
                "200 OK",
                json!({ "automation": now, "automations": [], "features": ["worktree"] }),
            )
        });
        assert!(
            matches!(save(&api, Some(&was), &body), Ok(Saved::Conflict(_))),
            "{body}"
        );
        assert!(writes(&requests).is_empty());
    }
}

#[test]
fn a_new_worktree_automation_is_turned_on_only_once_kept() {
    let body = json!({
        "name": "Nightly", "config": {"kind": "daily"},
        "worktree": {"base_ref": "main", "from_origin": false},
    });
    for keeps in [true, false] {
        let (api, requests) = cloud(move |line, _| {
            let worktree = keeps.then(|| json!({"base_ref": "main", "from_origin": false}));
            let made = automation(&json!({"enabled": false, "worktree": worktree}));
            if line.starts_with("GET ") {
                (
                    "200 OK",
                    json!({"automations": [], "features": ["worktree"]}),
                )
            } else {
                ("200 OK", json!({ "automation": made }))
            }
        });
        let Ok(Saved::Done { problem, .. }) = save(&api, None, &body) else {
            panic!("not saved");
        };
        let sent = writes(&requests);
        assert_eq!(sent[0].1["enabled"], false);
        if keeps {
            assert_eq!(problem, None);
            assert_eq!(sent[1].1, json!({"enabled": true}));
        } else {
            assert!(problem.unwrap().contains("It is off"));
            assert_eq!(sent.len(), 1);
        }
    }
    // Left on and unpausable: which one, and what it lacks.
    let (api, _) = cloud(|line, _| {
        if line.starts_with("GET ") {
            (
                "200 OK",
                json!({"automations": [], "features": ["worktree"]}),
            )
        } else if line.starts_with("PATCH ") {
            ("500 Internal Server Error", json!({"error": "no"}))
        } else {
            ("200 OK", json!({ "automation": automation(&json!({})) }))
        }
    });
    let Ok(Saved::Done { problem, .. }) = save(&api, None, &body) else {
        panic!("not saved");
    };
    let problem = problem.unwrap();
    assert!(problem.contains("Nightly") && problem.contains("a1") && problem.contains("worktree"));
}
