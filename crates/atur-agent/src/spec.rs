//! Which agent to start, and how.

use std::path::PathBuf;

/// The protocol an agent speaks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentKind {
    Claude,
    Codex,
    Acp,
}

/// How much the agent may do without asking.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Access {
    /// Ask before commands and edits the agent does not consider safe.
    #[default]
    Ask,
    /// Edit files in the project without asking; ask before commands.
    AcceptEdits,
    /// Never ask. Only for trusted, sandboxed or throwaway checkouts.
    Full,
}

impl Access {
    /// Claude Code's `--permission-mode`, in a thread and in a terminal.
    pub fn claude_permission_mode(self) -> &'static str {
        match self {
            Self::Ask => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Full => "bypassPermissions",
        }
    }

    /// Codex's approval policy and sandbox, in a thread and in a terminal
    /// (`--ask-for-approval`, `--sandbox`).
    pub fn codex_policy(self) -> (&'static str, &'static str) {
        match self {
            Self::Ask | Self::AcceptEdits => ("on-request", "workspace-write"),
            Self::Full => ("never", "danger-full-access"),
        }
    }
}

/// Everything needed to start one agent run.
///
/// `Debug` hides the values of `env`, which hold secrets such as the Z.ai
/// token.
#[derive(Clone)]
pub struct AgentSpec {
    pub kind: AgentKind,
    pub program: String,
    /// Arguments before the ones the adapter adds.
    pub args: Vec<String>,
    /// Extra environment variables, such as a Z.ai endpoint for Claude Code.
    pub env: Vec<(String, String)>,
    /// Variables the agent must not inherit, such as a `CLAUDE_CONFIG_DIR`
    /// of the server's environment when the session lives in the default
    /// folder.
    pub env_remove: Vec<String>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    /// The reasoning effort, such as `high`; the model's default when `None`.
    pub effort: Option<String>,
    /// Claude Code's fast mode.
    pub fast: bool,
    /// The Codex service tier each turn asks for, such as `fast` or
    /// `default`; `None` sends none.
    pub service_tier: Option<String>,
    /// A session to continue instead of starting a new one.
    pub resume: Option<String>,
    /// Continues `resume` only up to the end of the turn this names, which
    /// an earlier run reported as [`crate::ThreadEvent::Checkpoint`]: what
    /// came after is left out of the conversation, not deleted. Claude Code:
    /// `--resume-session-at <message uuid>`, continuing the same session
    /// (the cut is a branch of its transcript). Codex: `thread/fork` with
    /// `lastTurnId`, which makes a thread of its own and leaves the first
    /// as it was (the new ID arrives as `Ready`). Ignored without `resume`.
    pub resume_at: Option<String>,
    /// Makes the continued conversation a session of its own, so the
    /// original is not extended: Claude Code's `--fork-session`. Codex always
    /// forks when `resume_at` is set.
    pub fork: bool,
    pub access: Access,
    /// Plan mode: the agent explores without changing anything and proposes
    /// a plan ([`crate::ThreadEvent::PlanProposed`]). Claude Code starts in
    /// its `plan` permission mode, which wins over `access`; Codex asks for
    /// its `plan` collaboration mode with each turn.
    pub plan: bool,
    /// An MCP server the agent gets beside the user's own. Not for ACP
    /// agents.
    pub tools: Option<ToolServer>,
}

/// An MCP server the agent starts and talks to over its standard input and
/// output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolServer {
    /// Letters, digits, `-` and `_`.
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    /// Shown in the agent's command line: no secrets.
    pub env: Vec<(String, String)>,
    /// Its tools that run without asking.
    pub allowed: Vec<String>,
    /// Its tools that ask every time: never allowed for a whole session,
    /// and set to ask in Codex's configuration.
    pub asked: Vec<String>,
}

impl ToolServer {
    /// Claude Code's `--mcp-config`, which adds to the servers the user set
    /// up unless `--strict-mcp-config` is given, and `--allowedTools`.
    fn claude_args(&self) -> Vec<String> {
        let env: serde_json::Map<String, serde_json::Value> = self
            .env
            .iter()
            .map(|(name, value)| (name.clone(), value.clone().into()))
            .collect();
        let server = serde_json::json!({
            "type": "stdio",
            "command": self.program,
            "args": self.args,
            "env": env,
        });
        let config = serde_json::json!({ "mcpServers": { self.name.as_str(): server } });
        let allowed: Vec<String> = self
            .allowed
            .iter()
            .map(|tool| format!("mcp__{}__{tool}", self.name))
            .collect();
        vec![
            "--mcp-config".to_owned(),
            config.to_string(),
            "--allowedTools".to_owned(),
            allowed.join(","),
        ]
    }

    /// Codex's `-c` overrides, which add one server to those of its
    /// `config.toml`. A JSON string, or a list of them, reads the same in
    /// TOML.
    fn codex_args(&self) -> Vec<String> {
        let text = |text: &str| serde_json::Value::from(text).to_string();
        let env: Vec<String> = self
            .env
            .iter()
            .map(|(name, value)| format!("{} = {}", text(name), text(value)))
            .collect();
        let mut settings = vec![
            format!("command={}", text(&self.program)),
            format!("args={}", serde_json::Value::from(self.args.clone())),
            format!("env={{{}}}", env.join(", ")),
            format!("tool_timeout_sec={}", TOOL_TIMEOUT.as_secs()),
        ];
        settings.extend(
            self.allowed
                .iter()
                .map(|tool| format!("tools.{tool}.approval_mode=\"approve\"")),
        );
        settings.extend(
            self.asked
                .iter()
                .map(|tool| format!("tools.{tool}.approval_mode=\"prompt\"")),
        );
        settings
            .into_iter()
            .flat_map(|setting| {
                [
                    "-c".to_owned(),
                    format!("mcp_servers.{}.{setting}", self.name),
                ]
            })
            .collect()
    }
}

/// How long Codex waits for a tool, which may itself wait half an hour for
/// other threads. Claude Code waits longer by itself.
const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(31);

impl std::fmt::Debug for AgentSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<String> = self.env.iter().map(|(k, _)| format!("{k}=…")).collect();
        f.debug_struct("AgentSpec")
            .field("kind", &self.kind)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &env)
            .field("env_remove", &self.env_remove)
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("fast", &self.fast)
            .field("service_tier", &self.service_tier)
            .field("resume", &self.resume)
            .field("resume_at", &self.resume_at)
            .field("fork", &self.fork)
            .field("access", &self.access)
            .field("plan", &self.plan)
            .field("tools", &self.tools)
            .finish()
    }
}

impl AgentSpec {
    fn new(kind: AgentKind, program: &str, cwd: PathBuf) -> Self {
        Self {
            kind,
            program: program.to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            env_remove: Vec::new(),
            cwd,
            model: None,
            effort: None,
            fast: false,
            service_tier: None,
            resume: None,
            resume_at: None,
            fork: false,
            access: Access::default(),
            plan: false,
            tools: None,
        }
    }

    /// Claude Code with the user's own sign-in.
    pub fn claude(cwd: PathBuf) -> Self {
        Self::new(AgentKind::Claude, "claude", cwd)
    }

    /// Claude Code against Z.ai's Anthropic-compatible endpoint, with GLM
    /// models in place of Claude's.
    ///
    /// `config_dir` becomes `CLAUDE_CONFIG_DIR` and must be a folder of its
    /// own: the `env` of the user's `settings.json` wins over the process
    /// environment, so a user whose settings name another endpoint would
    /// otherwise reach that endpoint instead of Z.ai. It also keeps the Z.ai
    /// sessions and sign-in apart from the user's Anthropic ones.
    pub fn zai(cwd: PathBuf, token: &str, config_dir: &std::path::Path) -> Self {
        let mut spec = Self::new(AgentKind::Claude, "claude", cwd);
        spec.env = vec![
            (
                "ANTHROPIC_BASE_URL".to_owned(),
                "https://api.z.ai/api/anthropic".to_owned(),
            ),
            ("ANTHROPIC_AUTH_TOKEN".to_owned(), token.to_owned()),
            // An API key would win over the token.
            ("ANTHROPIC_API_KEY".to_owned(), String::new()),
            ("API_TIMEOUT_MS".to_owned(), "3000000".to_owned()),
            (
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
                "1".to_owned(),
            ),
            (
                "CLAUDE_CONFIG_DIR".to_owned(),
                config_dir.to_string_lossy().into_owned(),
            ),
        ];
        spec
    }

    pub fn codex(cwd: PathBuf) -> Self {
        Self::new(AgentKind::Codex, "codex", cwd)
    }

    /// Google's Antigravity CLI, which speaks ACP itself.
    pub fn antigravity(cwd: PathBuf) -> Self {
        let mut spec = Self::new(AgentKind::Acp, "agy", cwd);
        spec.args = vec!["acp".to_owned()];
        spec
    }

    /// Refuses a model or session ID that the agent's command line would read
    /// as an option: Claude's `--resume` takes an optional value, so a
    /// "session" such as `--dangerously-skip-permissions` would be a flag.
    pub fn check_arguments(&self) -> std::io::Result<()> {
        for value in [&self.model, &self.effort, &self.resume, &self.resume_at]
            .into_iter()
            .flatten()
        {
            if value.is_empty() || value.starts_with('-') || value.chars().any(char::is_whitespace)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a model or session ID must not look like an option",
                ));
            }
        }
        Ok(())
    }

    /// Claude Code's permission mode: plan mode wins over the access.
    pub(crate) fn claude_mode(&self) -> &'static str {
        if self.plan {
            "plan"
        } else {
            self.access.claude_permission_mode()
        }
    }

    /// The full argument list: the spec's own arguments, then the adapter's.
    pub fn command_args(&self) -> Vec<String> {
        let mut args = self.args.clone();
        match self.kind {
            AgentKind::Claude => {
                args.extend(
                    [
                        "-p",
                        "--input-format",
                        "stream-json",
                        "--output-format",
                        "stream-json",
                        "--verbose",
                        "--include-partial-messages",
                        // Echoes the messages it read, which tells a steer the
                        // turn took from one it runs next.
                        "--replay-user-messages",
                        "--permission-prompt-tool",
                        "stdio",
                        "--permission-mode",
                        self.claude_mode(),
                    ]
                    .map(str::to_owned),
                );
                if let Some(tools) = &self.tools {
                    args.extend(tools.claude_args());
                }
                if let Some(model) = &self.model {
                    args.extend(["--model".to_owned(), model.clone()]);
                }
                if let Some(effort) = &self.effort {
                    args.extend(["--effort".to_owned(), effort.clone()]);
                }
                if self.fast {
                    args.extend(["--settings".to_owned(), r#"{"fastMode":true}"#.to_owned()]);
                }
                if let Some(session) = &self.resume {
                    args.extend(["--resume".to_owned(), session.clone()]);
                    // Print mode only; the CLI lists no such option in its
                    // help, but reads it: it refuses an unknown message.
                    if let Some(message) = &self.resume_at {
                        args.extend(["--resume-session-at".to_owned(), message.clone()]);
                    }
                    if self.fork {
                        args.push("--fork-session".to_owned());
                    }
                }
            }
            AgentKind::Codex => {
                args.push("app-server".to_owned());
                if let Some(tools) = &self.tools {
                    args.extend(tools.codex_args());
                }
            }
            AgentKind::Acp => {}
        }
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zai_overrides_the_endpoint_and_clears_the_api_key() {
        let spec = AgentSpec::zai(
            PathBuf::from("/work"),
            "secret",
            std::path::Path::new("/cfg/zai"),
        );
        let get = |key: &str| {
            spec.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            get("ANTHROPIC_BASE_URL"),
            Some("https://api.z.ai/api/anthropic")
        );
        assert_eq!(get("ANTHROPIC_AUTH_TOKEN"), Some("secret"));
        assert_eq!(get("ANTHROPIC_API_KEY"), Some(""));
        assert_eq!(get("CLAUDE_CONFIG_DIR"), Some("/cfg/zai"));
        assert_eq!(spec.kind, AgentKind::Claude);
    }

    #[test]
    fn claude_takes_the_effort_and_fast_mode() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.model = Some("claude-sonnet-5-5".to_owned());
        spec.effort = Some("high".to_owned());
        spec.fast = true;
        let args = spec.command_args();
        let after = |flag: &str| {
            args.iter()
                .position(|arg| arg == flag)
                .and_then(|index| args.get(index + 1))
                .map(String::as_str)
        };
        assert_eq!(after("--model"), Some("claude-sonnet-5-5"));
        assert_eq!(after("--effort"), Some("high"));
        assert_eq!(after("--settings"), Some(r#"{"fastMode":true}"#));
        spec.fast = false;
        spec.effort = None;
        let args = spec.command_args();
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--effort" || arg == "--settings")
        );
        spec.effort = Some("--max".to_owned());
        assert!(spec.check_arguments().is_err());
    }

    #[test]
    fn option_like_values_are_refused() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.resume = Some("--dangerously-skip-permissions".to_owned());
        assert!(spec.check_arguments().is_err());
        spec.resume = Some("b2b4ed76-d9bd".to_owned());
        spec.model = Some("glm-5.3[1m]".to_owned());
        assert!(spec.check_arguments().is_ok());
    }

    #[test]
    fn debug_output_hides_secrets() {
        let spec = AgentSpec::zai(
            PathBuf::from("/work"),
            "secret-token",
            std::path::Path::new("/cfg"),
        );
        let shown = format!("{spec:?}");
        assert!(!shown.contains("secret-token"));
        assert!(shown.contains("ANTHROPIC_AUTH_TOKEN=…"));
    }

    #[test]
    fn claude_resume_and_access_reach_the_command_line() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.resume = Some("abc".to_owned());
        spec.access = Access::Full;
        let args = spec.command_args();
        let joined = args.join(" ");
        assert!(joined.contains("--permission-mode bypassPermissions"));
        assert!(joined.ends_with("--resume abc"));
    }

    #[test]
    fn claude_resumes_up_to_a_message_and_forks() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.resume = Some("sess-1".to_owned());
        spec.resume_at = Some("6f1c0a52-0000-4000-8000-000000000001".to_owned());
        let joined = spec.command_args().join(" ");
        assert!(
            joined.ends_with(
                "--resume sess-1 --resume-session-at 6f1c0a52-0000-4000-8000-000000000001"
            ),
            "{joined}"
        );
        assert!(!joined.contains("--fork-session"));
        spec.fork = true;
        assert!(spec.command_args().join(" ").ends_with("--fork-session"));
        // Neither means anything without a session to continue.
        spec.resume = None;
        let joined = spec.command_args().join(" ");
        assert!(!joined.contains("--resume-session-at") && !joined.contains("--fork-session"));
        // A message that reads as an option is refused, as a session is.
        spec.resume = Some("sess-1".to_owned());
        spec.resume_at = Some("--dangerously-skip-permissions".to_owned());
        assert!(spec.check_arguments().is_err());
    }

    #[test]
    fn a_tool_server_is_added_to_the_users_own() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.tools = Some(ToolServer {
            name: "atur".to_owned(),
            program: "/Apps/Atur \"T\".app/atur-term".to_owned(),
            args: vec!["mcp".to_owned()],
            env: vec![("THREAD".to_owned(), "2a".to_owned())],
            allowed: vec!["look".to_owned(), "read".to_owned()],
            asked: vec!["merge".to_owned()],
        });
        let args = spec.command_args();
        let after = |flag: &str| {
            let index = args.iter().position(|arg| arg == flag);
            index.and_then(|index| args.get(index + 1)).cloned()
        };
        let config: serde_json::Value =
            serde_json::from_str(&after("--mcp-config").unwrap_or_default()).unwrap_or_default();
        let server = &config["mcpServers"]["atur"];
        assert_eq!(server["command"], "/Apps/Atur \"T\".app/atur-term");
        assert_eq!(server["env"]["THREAD"], "2a");
        assert_eq!(
            after("--allowedTools").as_deref(),
            Some("mcp__atur__look,mcp__atur__read")
        );
        assert!(!args.iter().any(|arg| arg == "--strict-mcp-config"));

        spec.kind = AgentKind::Codex;
        let args = spec.command_args();
        assert_eq!(args[..2], ["app-server", "-c"]);
        for setting in [
            r#"mcp_servers.atur.command="/Apps/Atur \"T\".app/atur-term""#,
            r#"mcp_servers.atur.args=["mcp"]"#,
            r#"mcp_servers.atur.env={"THREAD" = "2a"}"#,
            r#"mcp_servers.atur.tools.look.approval_mode="approve""#,
            r#"mcp_servers.atur.tools.merge.approval_mode="prompt""#,
        ] {
            assert!(args.iter().any(|arg| arg == setting), "{setting}: {args:?}");
        }
    }

    #[test]
    fn claude_plan_mode_wins_over_access() {
        let mut spec = AgentSpec::claude(PathBuf::from("/work"));
        spec.access = Access::Full;
        spec.plan = true;
        let joined = spec.command_args().join(" ");
        assert!(joined.contains("--permission-mode plan"));
        assert!(!joined.contains("bypassPermissions"));
        spec.plan = false;
        assert!(
            spec.command_args()
                .join(" ")
                .contains("--permission-mode bypassPermissions")
        );
    }
}
