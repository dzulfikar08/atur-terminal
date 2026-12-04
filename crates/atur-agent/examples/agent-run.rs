//! Runs one prompt through an agent and prints its events, allowing every
//! approval. For trying an agent by hand:
//!
//! `cargo run -p atur-agent --example agent-run -- codex /path/to/repo "Fix the typo in README"`
//!
//! Agents: `claude`, `zai` (token in `ZAI_TOKEN`, a Claude Code config folder
//! of its own in `ZAI_CONFIG_DIR`), `codex`, `agy`.

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;

use atur_agent::{AgentRun, AgentSpec, Decision, ThreadEvent};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [agent, cwd, prompt] = args.as_slice() else {
        eprintln!("usage: agent-run <claude|zai|codex|agy> <dir> <prompt>");
        return ExitCode::FAILURE;
    };
    let cwd = PathBuf::from(cwd);
    let spec = match agent.as_str() {
        "claude" => AgentSpec::claude(cwd),
        "zai" => AgentSpec::zai(
            cwd,
            &std::env::var("ZAI_TOKEN").unwrap_or_default(),
            &PathBuf::from(std::env::var("ZAI_CONFIG_DIR").unwrap_or_default()),
        ),
        "codex" => AgentSpec::codex(cwd),
        "agy" => AgentSpec::antigravity(cwd),
        other => {
            eprintln!("unknown agent {other}");
            return ExitCode::FAILURE;
        }
    };
    let (run, events) = match AgentRun::start(&spec) {
        Ok(started) => started,
        Err(error) => {
            eprintln!("could not start {}: {error}", spec.program);
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = run.prompt(prompt) {
        eprintln!("could not send the prompt: {error}");
        return ExitCode::FAILURE;
    }
    for event in events {
        match &event {
            ThreadEvent::TextDelta { .. } | ThreadEvent::ToolOutput { .. } => continue,
            ThreadEvent::ApprovalRequested(approval) => {
                println!("{event:?}");
                if let Err(error) = run.answer(&approval.id, Decision::Allow) {
                    eprintln!("could not answer: {error}");
                }
                continue;
            }
            _ => println!("{event:?}"),
        }
        match event {
            ThreadEvent::TurnFinished(_) => {
                run.stop();
                return ExitCode::SUCCESS;
            }
            ThreadEvent::Exited { .. } => return ExitCode::FAILURE,
            _ => {}
        }
    }
    ExitCode::FAILURE
}
