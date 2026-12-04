//! Asks an agent which models it offers: Claude Code through the stream-json
//! `initialize` control request, Codex through `model/list` of its app
//! server. Each answer depends on the computer's sign-in and the agent's
//! version, so the server asks the agents instead of keeping a list.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};

use crate::{AgentKind, AgentSpec};

/// One model an agent offers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelInfo {
    /// What the agent takes as its model, such as `claude-opus-5-5`.
    pub id: String,
    /// Its name for people, such as `Opus 5.5`.
    pub label: String,
    /// The reasoning efforts it takes, lowest first; empty when it has none.
    pub efforts: Vec<String>,
    /// The effort it uses when none is chosen, when the agent says.
    pub default_effort: Option<String>,
    /// Whether the agent uses it when none is chosen.
    pub default: bool,
    /// Whether Claude Code offers its fast mode for it.
    pub fast: bool,
    /// The Codex service tiers it offers besides the standard one, such as
    /// `fast`.
    pub service_tiers: Vec<String>,
}

/// The most pages of models read from Codex.
const MAX_PAGES: u64 = 20;

/// A command or skill an agent offers, typed as `/name`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AgentCommand {
    pub name: String,
    pub description: String,
    /// What it takes after its name, such as `[file]`.
    pub hint: String,
}

/// What an agent offers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AgentListing {
    pub models: Vec<ModelInfo>,
    /// Claude Code's commands and skills outside any project.
    pub commands: Vec<AgentCommand>,
}

/// The commands in Claude Code's `initialize` reply.
pub fn claude_commands(reply: &Value) -> Vec<AgentCommand> {
    // Listed once each, as the CLI may list a name twice.
    let mut seen = std::collections::HashSet::new();
    reply["commands"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|entry| {
            let name = entry["name"].as_str()?.trim_start_matches('/');
            (!name.is_empty() && seen.insert(name.to_owned())).then(|| AgentCommand {
                name: name.to_owned(),
                description: entry["description"].as_str().unwrap_or_default().to_owned(),
                hint: entry["argumentHint"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect()
}

/// Asks the agent `spec` starts for its models, waiting at most `timeout`.
///
/// Claude Code starts with hooks off and without saving a session, and is
/// stopped once it answered, before any prompt.
pub fn list_models(spec: &AgentSpec, timeout: Duration) -> io::Result<AgentListing> {
    let Some((args, request)) = probe(spec) else {
        return Ok(AgentListing::default());
    };
    let mut command = Command::new(&spec.program);
    for name in &spec.env_remove {
        command.env_remove(name);
    }
    let mut child = command
        .args(&args)
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let group = Pid::from_raw(i32::try_from(child.id()).unwrap_or(0));
    let stop = |child: &mut std::process::Child| {
        if let Some(group) = group {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        stop(&mut child);
        return Err(io::Error::other("the agent's pipes did not open"));
    };
    let (lines, received) = mpsc::channel();
    let reading = std::thread::Builder::new()
        .name("atur-agent-models".to_owned())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = reading {
        stop(&mut child);
        return Err(error);
    }
    let written = request.iter().try_for_each(|message| -> io::Result<()> {
        writeln!(stdin, "{message}")?;
        stdin.flush()
    });
    let answer = written.and_then(|()| read_answer(spec.kind, &received, &mut stdin, timeout));
    drop(stdin);
    stop(&mut child);
    answer
}

/// The probe's command line and the messages that ask for the models.
fn probe(spec: &AgentSpec) -> Option<(Vec<String>, Vec<Value>)> {
    let (args, request) = match spec.kind {
        AgentKind::Claude => {
            let mut args = spec.args.clone();
            args.extend(
                [
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--no-session-persistence",
                    "--settings",
                    r#"{"disableAllHooks":true}"#,
                ]
                .map(str::to_owned),
            );
            let initialize = json!({
                "type": "control_request",
                "request_id": "models",
                "request": { "subtype": "initialize" },
            });
            (args, vec![initialize])
        }
        AgentKind::Codex => {
            let mut args = spec.args.clone();
            args.push("app-server".to_owned());
            let requests = vec![
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": { "clientInfo": { "name": "atur", "version": env!("CARGO_PKG_VERSION") } } }),
                json!({ "jsonrpc": "2.0", "method": "initialized" }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "model/list", "params": {} }),
            ];
            (args, requests)
        }
        AgentKind::Acp => return None,
    };
    Some((args, request))
}

/// Waits for the reply to the models request among the agent's lines.
fn read_answer(
    kind: AgentKind,
    received: &mpsc::Receiver<String>,
    agent: &mut impl Write,
    timeout: Duration,
) -> io::Result<AgentListing> {
    let deadline = Instant::now() + timeout;
    // Codex lists its models a page at a time.
    let mut models = Vec::new();
    let mut page_id = 2_u64;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = match received.recv_timeout(left) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the agent did not list its models in time",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(
                    "the agent ended before listing its models",
                ));
            }
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match kind {
            AgentKind::Claude
                if message["type"] == "control_response"
                    && message["response"]["request_id"] == "models" =>
            {
                if message["response"]["subtype"] == "error" {
                    return Err(io::Error::other(
                        message["response"]["error"]
                            .as_str()
                            .unwrap_or("Claude Code refused to list its models")
                            .to_owned(),
                    ));
                }
                let reply = &message["response"]["response"];
                return Ok(AgentListing {
                    models: claude_models(reply),
                    commands: claude_commands(reply),
                });
            }
            // A reply, not a request of Codex's that has an ID too.
            AgentKind::Codex if message["id"] == page_id && message.get("method").is_none() => {
                if let Some(error) = message.get("error") {
                    return Err(io::Error::other(
                        error["message"]
                            .as_str()
                            .unwrap_or("Codex refused to list its models")
                            .to_owned(),
                    ));
                }
                models.extend(codex_models(&message["result"]));
                match message["result"]["nextCursor"].as_str() {
                    Some(cursor) if page_id < MAX_PAGES + 1 && !cursor.is_empty() => {
                        page_id += 1;
                        let next = json!({ "jsonrpc": "2.0", "id": page_id, "method": "model/list",
                            "params": { "cursor": cursor } });
                        writeln!(agent, "{next}")?;
                        agent.flush()?;
                    }
                    _ => {
                        return Ok(AgentListing {
                            models,
                            commands: Vec::new(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// The context window of a Claude model, in tokens, as far as its ID says:
/// Claude Code marks the 1M-token variants with a `[1m]` suffix, and the
/// current 5-family models (Opus, Sonnet, Fable) report 1M in their results.
/// Claude reports the real size in each turn's result, which wins over this.
pub fn claude_context_window(model: Option<&str>) -> u64 {
    let big = |model: &str| {
        model.ends_with("[1m]")
            || ["claude-opus-5-", "claude-sonnet-5-", "claude-fable-5-"]
                .iter()
                .any(|prefix| model.starts_with(prefix))
    };
    if model.is_some_and(big) {
        1_000_000
    } else {
        200_000
    }
}

/// The models in Claude Code's `initialize` reply. Its `default` entry
/// stands for another model, which it marks as the default.
pub fn claude_models(reply: &Value) -> Vec<ModelInfo> {
    let entries = reply["models"].as_array().map_or(&[][..], Vec::as_slice);
    let id_of = |entry: &Value| {
        entry["resolvedModel"]
            .as_str()
            .or_else(|| entry["value"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let default = entries
        .iter()
        .find(|entry| entry["value"] == "default")
        .map(id_of);
    let mut models: Vec<ModelInfo> = Vec::new();
    for entry in entries.iter().filter(|entry| entry["value"] != "default") {
        let id = id_of(entry);
        if id.is_empty() || models.iter().any(|model| model.id == id) {
            continue;
        }
        // "Opus 5.5 · Best for everyday, complex tasks · $4/$20 per Mtok"
        let label = entry["description"]
            .as_str()
            .and_then(|text| text.split(" · ").next())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| entry["displayName"].as_str())
            .unwrap_or(&id)
            .trim()
            .to_owned();
        let efforts = if entry["supportsEffort"] == true {
            strings(&entry["supportedEffortLevels"])
        } else {
            Vec::new()
        };
        models.push(ModelInfo {
            default: default.as_deref() == Some(id.as_str()),
            id,
            label,
            efforts,
            default_effort: None,
            fast: entry["supportsFastMode"] == true,
            service_tiers: Vec::new(),
        });
    }
    models
}

/// The models in Codex's `model/list` result, without hidden ones.
pub fn codex_models(result: &Value) -> Vec<ModelInfo> {
    let entries = result["data"].as_array().map_or(&[][..], Vec::as_slice);
    entries
        .iter()
        .filter(|entry| entry["hidden"] != true)
        .filter_map(|entry| {
            let id = entry["model"].as_str().or_else(|| entry["id"].as_str())?;
            let tiers = match entry["serviceTiers"].as_array() {
                Some(tiers) if !tiers.is_empty() => tiers
                    .iter()
                    .filter_map(|tier| tier["id"].as_str().map(str::to_owned))
                    .collect(),
                _ => strings(&entry["additionalSpeedTiers"]),
            };
            Some(ModelInfo {
                id: id.to_owned(),
                label: entry["displayName"].as_str().unwrap_or(id).to_owned(),
                efforts: entry["supportedReasoningEfforts"]
                    .as_array()
                    .map(|efforts| {
                        efforts
                            .iter()
                            .filter_map(|effort| effort["reasoningEffort"].as_str())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                default_effort: entry["defaultReasoningEffort"].as_str().map(str::to_owned),
                default: entry["isDefault"] == true,
                fast: false,
                service_tiers: tiers,
            })
        })
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_lists_its_models_once_each() {
        let reply = json!({ "models": [
            { "value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)",
              "description": "Use the default model (currently Opus 5.5)", "supportsEffort": true,
              "supportedEffortLevels": ["low", "high"], "supportsFastMode": true },
            { "value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus",
              "description": "Opus 5.5 · Best for everyday, complex tasks · $4/$20 per Mtok",
              "supportsEffort": true, "supportedEffortLevels": ["low", "medium", "high"], "supportsFastMode": true },
            { "value": "haiku", "resolvedModel": "claude-haiku-5-5", "displayName": "Haiku",
              "description": "", "supportsEffort": false, "supportedEffortLevels": ["low"] },
        ]});
        let models = claude_models(&reply);
        assert_eq!(
            models,
            [
                ModelInfo {
                    id: "claude-opus-5-5".to_owned(),
                    label: "Opus 5.5".to_owned(),
                    efforts: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
                    default_effort: None,
                    default: true,
                    fast: true,
                    service_tiers: Vec::new(),
                },
                ModelInfo {
                    id: "claude-haiku-5-5".to_owned(),
                    label: "Haiku".to_owned(),
                    ..ModelInfo::default()
                },
            ]
        );
        assert!(claude_models(&json!({})).is_empty());
        let commands = claude_commands(&json!({ "commands": [
            { "name": "review", "description": "Review a PR", "argumentHint": "[pr]" },
            { "name": "/compact", "description": "" },
            { "description": "no name" },
        ]}));
        assert_eq!(
            commands,
            [
                AgentCommand {
                    name: "review".into(),
                    description: "Review a PR".into(),
                    hint: "[pr]".into(),
                },
                AgentCommand {
                    name: "compact".into(),
                    ..AgentCommand::default()
                },
            ]
        );
    }

    #[test]
    fn codex_lists_its_visible_models_with_their_tiers() {
        let result = json!({ "data": [
            { "id": "gpt-6-luna", "model": "gpt-6-luna", "displayName": "GPT-6-Luna", "hidden": false,
              "isDefault": true, "defaultReasoningEffort": "medium",
              "supportedReasoningEfforts": [{ "reasoningEffort": "low", "description": "" },
                                            { "reasoningEffort": "max", "description": "" }],
              "serviceTiers": [{ "id": "fast", "name": "Fast", "description": "" }] },
            { "id": "old", "model": "old", "displayName": "Old", "hidden": true, "isDefault": false,
              "defaultReasoningEffort": "low", "supportedReasoningEfforts": [] },
            { "id": "terra", "model": "gpt-5.6-terra", "displayName": "GPT-5.6-Terra", "hidden": false,
              "isDefault": false, "defaultReasoningEffort": "high", "supportedReasoningEfforts": [],
              "additionalSpeedTiers": ["priority"] },
        ], "nextCursor": null });
        let models = codex_models(&result);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-6-luna");
        assert_eq!(models[0].efforts, ["low", "max"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert!(models[0].default);
        assert_eq!(models[0].service_tiers, ["fast"]);
        assert_eq!(models[1].id, "gpt-5.6-terra");
        assert_eq!(models[1].service_tiers, ["priority"]);
    }

    /// Asks this computer's Claude Code and Codex; run by hand.
    #[test]
    #[ignore = "starts the installed agents"]
    fn the_installed_agents_list_their_models() {
        for spec in [
            AgentSpec::claude(std::env::temp_dir()),
            AgentSpec::codex(std::env::temp_dir()),
        ] {
            let listing = list_models(&spec, Duration::from_secs(60)).unwrap();
            println!("{:?}: {listing:#?}", spec.kind);
            assert!(!listing.models.is_empty());
        }
    }

    /// Codex's pages are read to the last; a request of Codex's with the
    /// same ID is not the answer.
    #[test]
    fn every_page_of_codex_models_is_read() {
        let (lines, received) = mpsc::channel();
        let page = |id: u64, model: &str, cursor: Value| {
            json!({ "id": id, "result": { "data": [{ "id": model, "model": model, "displayName": model,
                "hidden": false, "isDefault": false, "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [] }], "nextCursor": cursor } })
            .to_string()
        };
        lines
            .send(
                json!({ "id": 2, "method": "item/tool/requestUserInput", "params": {} })
                    .to_string(),
            )
            .unwrap();
        lines.send(page(2, "one", json!("next"))).unwrap();
        lines.send(page(3, "two", Value::Null)).unwrap();
        let mut sent = Vec::new();
        let models = read_answer(
            AgentKind::Codex,
            &received,
            &mut sent,
            Duration::from_secs(1),
        )
        .unwrap();
        let ids: Vec<_> = models
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["one", "two"]);
        let request: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(request["params"]["cursor"], "next");
        assert_eq!(request["id"], 3);
        // Nothing more: the deadline passes.
        drop(lines);
        let (_lines, silent) = mpsc::channel::<String>();
        assert!(
            read_answer(
                AgentKind::Claude,
                &silent,
                &mut Vec::new(),
                Duration::from_millis(10)
            )
            .is_err()
        );
    }

    #[test]
    fn a_missing_agent_is_an_error() {
        let mut spec = AgentSpec::codex(std::env::temp_dir());
        spec.program = "/nonexistent/atur-agent-probe".to_owned();
        assert!(list_models(&spec, Duration::from_secs(1)).is_err());
    }
}
