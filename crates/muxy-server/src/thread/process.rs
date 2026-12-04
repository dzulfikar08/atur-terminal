//! The agent process running in a terminal session: where it keeps its
//! sessions, when it started, and the session it was told to resume.
//!
//! Each shell the server starts carries `ATUR_TERM_SERVER_ID` and
//! `ATUR_TERM_SESSION_ID`, and the programs it runs inherit them, so the
//! agent is the oldest process with this session's variables that reads as
//! Claude Code or Codex. Only Linux lets one process read another's
//! environment (`/proc/<pid>/environ`); elsewhere nothing is found and the
//! caller falls back to the server's own environment.

use std::collections::HashMap;
use std::time::SystemTime;

use muxy_protocol::{AgentProvider, SessionId};

/// What the session lookup needs to know about a terminal's agent.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct AgentProcess {
    pub(crate) args: Vec<String>,
    /// The variables that say where agents keep their sessions.
    pub(crate) env: HashMap<String, String>,
    pub(crate) started: Option<SystemTime>,
}

/// Variables kept from the agent's environment.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const KEPT: [&str; 3] = ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "HOME"];

impl AgentProcess {
    /// A variable of the agent's environment, if set and not empty.
    pub(crate) fn var(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// The session ID the agent was started to resume, such as `claude
    /// --resume <id>` or `codex resume <id>`.
    pub(crate) fn resumed(&self, provider: AgentProvider) -> Option<String> {
        resume_argument(provider, &self.args)
    }
}

/// Codex options that take a value, which would read as the session ID
/// (`codex resume --help`, 0.172). One missing here, or a newer one, can
/// still pass its value off as the ID; the lookup takes it only if it names
/// a session file or looks like a session ID.
const VALUED: [&str; 20] = [
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-C",
    "--cd",
    "--add-dir",
    "-i",
    "--image",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "--local-provider",
];

/// The session a command line resumes.
pub(crate) fn resume_argument(provider: AgentProvider, args: &[String]) -> Option<String> {
    let id = match provider {
        AgentProvider::Claude | AgentProvider::Zai => {
            args.iter().enumerate().find_map(|(at, arg)| {
                if let Some(value) = arg.strip_prefix("--resume=") {
                    return Some(value.to_owned());
                }
                matches!(arg.as_str(), "--resume" | "-r")
                    .then(|| args.get(at + 1).cloned())
                    .flatten()
            })
        }
        AgentProvider::Codex => {
            let at = args.iter().position(|arg| arg == "resume")?;
            let mut rest = args[at + 1..].iter();
            let mut id = None;
            while let Some(arg) = rest.next() {
                if VALUED.contains(&arg.as_str()) {
                    rest.next();
                } else if !arg.starts_with('-') {
                    id = Some(arg.clone());
                    break;
                }
            }
            id
        }
        _ => None,
    }?;
    muxy_protocol::is_agent_argument(&id).then_some(id)
}

/// Whether an environment (`NAME=value` entries split by NUL) is that of
/// `session` of the server `server`, and the variables kept from it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_environment(
    environment: &[u8],
    server: &str,
    session: SessionId,
) -> Option<HashMap<String, String>> {
    let mut ours = (false, false);
    let mut kept = HashMap::new();
    for entry in environment.split(|byte| *byte == 0) {
        let Ok(entry) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((name, value)) = entry.split_once('=') else {
            continue;
        };
        match name {
            "ATUR_TERM_SERVER_ID" => ours.0 = value == server,
            "ATUR_TERM_SESSION_ID" => ours.1 = value == session.get().to_string(),
            _ if KEPT.contains(&name) => {
                kept.insert(name.to_owned(), value.to_owned());
            }
            _ => {}
        }
    }
    (ours.0 && ours.1).then_some(kept)
}

/// The oldest process of `session` that runs `provider`.
#[cfg(target_os = "linux")]
pub(crate) fn find(
    server: &str,
    session: SessionId,
    provider: AgentProvider,
) -> Option<AgentProcess> {
    use std::fs;
    let boot = boot_time();
    fs::read_dir("/proc")
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let env = read_environment(
                &fs::read(format!("/proc/{pid}/environ")).ok()?,
                server,
                session,
            )?;
            let args: Vec<String> = fs::read(format!("/proc/{pid}/cmdline"))
                .ok()?
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let name = stat.get(stat.find('(')? + 1..stat.rfind(')')?)?.to_owned();
            let detected = crate::detection::identify(&name, &args)?;
            let same = detected == provider
                || matches!(
                    (detected, provider),
                    (AgentProvider::Claude, AgentProvider::Zai)
                        | (AgentProvider::Zai, AgentProvider::Claude)
                );
            if !same {
                return None;
            }
            let ticks = start_ticks(&stat);
            Some((
                ticks.unwrap_or(u64::MAX),
                AgentProcess {
                    args,
                    env,
                    started: ticks.zip(boot).map(|(ticks, boot)| {
                        // USER_HZ is 100 on every Linux the server runs on.
                        boot + std::time::Duration::from_millis(ticks * 10)
                    }),
                },
            ))
        })
        .min_by_key(|(ticks, _)| *ticks)
        .map(|(_, process)| process)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn find(
    _server: &str,
    _session: SessionId,
    _provider: AgentProvider,
) -> Option<AgentProcess> {
    None
}

/// Field 22 of `/proc/<pid>/stat`: clock ticks from boot to the start.
#[cfg(target_os = "linux")]
fn start_ticks(stat: &str) -> Option<u64> {
    stat.get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(target_os = "linux")]
fn boot_time() -> Option<SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let seconds: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn resumed_sessions_are_read_from_the_command_line() {
        let claude = AgentProvider::Claude;
        assert_eq!(
            resume_argument(claude, &args("node /x/claude --resume 0199-a --model opus")),
            Some("0199-a".to_owned())
        );
        assert_eq!(
            resume_argument(claude, &args("claude -r 0199-b")),
            Some("0199-b".to_owned())
        );
        assert_eq!(
            resume_argument(claude, &args("claude --resume=0199-c")),
            Some("0199-c".to_owned())
        );
        // A bare `--resume` opens a picker; a flag is no ID.
        assert_eq!(resume_argument(claude, &args("claude --resume")), None);
        assert_eq!(resume_argument(claude, &args("claude -r --verbose")), None);
        let codex = AgentProvider::Codex;
        assert_eq!(
            resume_argument(
                codex,
                &args("codex resume --no-daemon -a never -m gpt-5 019a-d")
            ),
            Some("019a-d".to_owned())
        );
        assert_eq!(resume_argument(codex, &args("codex resume --last")), None);
        assert_eq!(
            resume_argument(
                codex,
                &args("codex resume --add-dir ../shared -i a.png --enable x 019a-e")
            ),
            Some("019a-e".to_owned())
        );
        assert_eq!(resume_argument(codex, &args("codex -m gpt-5")), None);
    }

    #[test]
    fn only_this_sessions_environment_counts() {
        let session = SessionId::new(42).unwrap();
        let environment = b"HOME=/home/a\0ATUR_TERM_SERVER_ID=srv\0ATUR_TERM_SESSION_ID=42\0CLAUDE_CONFIG_DIR=/home/a/.claude-hub\0PATH=/bin\0";
        let kept = read_environment(environment, "srv", session).unwrap();
        let process = AgentProcess {
            env: kept,
            ..AgentProcess::default()
        };
        assert_eq!(
            process.var("CLAUDE_CONFIG_DIR"),
            Some("/home/a/.claude-hub")
        );
        assert_eq!(process.var("CODEX_HOME"), None);
        assert_eq!(process.var("PATH"), None);
        assert_eq!(read_environment(environment, "other", session), None);
        assert_eq!(
            read_environment(environment, "srv", SessionId::new(4).unwrap()),
            None
        );
    }

    /// The test process itself is no agent of any session.
    #[test]
    fn a_session_without_an_agent_has_no_agent_process() {
        assert_eq!(
            find("srv", SessionId::new(42).unwrap(), AgentProvider::Codex),
            None
        );
    }
}
