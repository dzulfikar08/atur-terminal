//! Which agents this server can start, and how.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use atur_agent::{Access, AgentSpec, ModelInfo};
use muxy_protocol::{
    AgentAccess, AgentHistory, AgentModel, AgentOption, AgentProvider, ErrorCode, ThreadSettings,
};

use super::discover::AgentHome;
use crate::ServerError;

/// The agents threads can run, in the order apps offer them.
pub(crate) const PROVIDERS: [AgentProvider; 4] = [
    AgentProvider::Claude,
    AgentProvider::Codex,
    AgentProvider::Zai,
    AgentProvider::Antigravity,
];

/// Claude Code's models until it lists its own: (id, name, fast mode).
const CLAUDE_MODELS: [(&str, &str, bool); 4] = [
    ("claude-opus-5-5", "Opus 5.5", true),
    ("claude-fable-5-2", "Fable 5.2", true),
    ("claude-sonnet-5-5", "Sonnet 5.5", false),
    ("claude-haiku-5-5", "Haiku 5.5", false),
];
/// What `claude --effort` takes.
const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The effort Claude Code uses for a model when none is chosen; it doesn't
/// say, so this follows T3 Code.
fn claude_default_effort(model: &str) -> Option<&'static str> {
    if model.contains("sonnet") {
        Some("high")
    } else if model.starts_with("claude-") {
        Some("medium")
    } else {
        None
    }
}
/// Codex's models until it lists its own.
const CODEX_MODELS: [(&str, &str); 3] = [
    ("gpt-6-luna", "GPT-6-Luna"),
    ("gpt-5.6-terra", "GPT-5.6-Terra"),
    ("gpt-5.6-luna", "GPT-5.6-Luna"),
];
const CODEX_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The Codex service tiers that are its fast mode, preferred first.
const CODEX_FAST_TIERS: [&str; 2] = ["fast", "priority"];
/// The Codex service tier of its standard speed.
const CODEX_STANDARD_TIER: &str = "default";
/// How long an agent's listed models are kept before it is asked again.
const PROBE_AGAIN: Duration = Duration::from_hours(1);
/// How long after a failed listing the agent is asked again.
const PROBE_RETRY: Duration = Duration::from_mins(10);
/// How long an agent may take to list its models.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// The agents that list their models.
const PROBED: [AgentProvider; 2] = [AgentProvider::Claude, AgentProvider::Codex];

/// The models of an agent that hasn't listed its own yet.
fn builtin_models(provider: AgentProvider) -> Vec<ModelInfo> {
    let owned = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    match provider {
        AgentProvider::Claude => CLAUDE_MODELS
            .iter()
            .enumerate()
            .map(|(index, (id, label, fast))| ModelInfo {
                id: (*id).to_owned(),
                label: (*label).to_owned(),
                efforts: owned(&CLAUDE_EFFORTS),
                default_effort: None,
                default: index == 0,
                fast: *fast,
                service_tiers: Vec::new(),
            })
            .collect(),
        AgentProvider::Codex => CODEX_MODELS
            .iter()
            .enumerate()
            .map(|(index, (id, label))| ModelInfo {
                id: (*id).to_owned(),
                label: (*label).to_owned(),
                efforts: owned(&CODEX_EFFORTS),
                default_effort: Some("medium".to_owned()),
                default: index == 0,
                fast: false,
                service_tiers: Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The Codex service tier that is a model's fast mode.
fn fast_tier(model: &ModelInfo) -> Option<&str> {
    CODEX_FAST_TIERS
        .into_iter()
        .find(|tier| model.service_tiers.iter().any(|offered| offered == tier))
}

/// Whether `provider`'s threads can run in plan mode: Claude Code (also
/// against Z.ai) through its `plan` permission mode and Codex through its
/// `plan` collaboration mode. Antigravity has neither.
fn plan_supported(provider: AgentProvider) -> bool {
    matches!(
        provider,
        AgentProvider::Claude | AgentProvider::Codex | AgentProvider::Zai
    )
}

/// Whether `provider`'s threads can rewind to before a prompt and fork:
/// Claude Code (also against Z.ai) continues a session up to one of its
/// messages (`--resume-session-at`, `--fork-session`) and Codex forks a
/// thread at one of its turns (`thread/fork` with `lastTurnId`). Antigravity's
/// ACP offers neither.
pub(super) fn rewind_supported(provider: AgentProvider) -> bool {
    matches!(
        provider,
        AgentProvider::Claude | AgentProvider::Codex | AgentProvider::Zai
    )
}

/// What apps are told of a model.
fn offered(provider: AgentProvider, model: &ModelInfo) -> AgentModel {
    AgentModel {
        id: model.id.clone(),
        label: model.label.clone(),
        efforts: model.efforts.clone(),
        default_effort: model.default_effort.clone().or_else(|| {
            (provider == AgentProvider::Claude)
                .then(|| claude_default_effort(&model.id))
                .flatten()
                .filter(|effort| model.efforts.iter().any(|offered| offered == effort))
                .map(str::to_owned)
        }),
        fast: match provider {
            AgentProvider::Claude => model.fast,
            AgentProvider::Codex => fast_tier(model).is_some(),
            _ => false,
        },
    }
}

/// The models an agent offers, its default first; empty for agents that
/// choose their own.
fn ordered(provider: AgentProvider, models: &[ModelInfo]) -> Vec<AgentModel> {
    let mut sorted: Vec<&ModelInfo> = models.iter().collect();
    // Stable: the agent's own order otherwise.
    sorted.sort_by_key(|model| !model.default);
    sorted
        .into_iter()
        .take(muxy_protocol::MAX_AGENT_MODELS)
        .map(|model| offered(provider, model))
        .collect()
}

/// What each agent last listed of its models.
#[derive(Debug, Default)]
struct Probes {
    /// The models each agent (by name) listed, and when.
    listed: HashMap<&'static str, (Instant, Vec<ModelInfo>)>,
    /// The commands each agent listed with its models.
    commands: HashMap<&'static str, Vec<muxy_protocol::AgentCommand>>,
    /// When each agent was last asked, listed or not.
    asked: HashMap<&'static str, Instant>,
    /// Agents being asked now.
    asking: HashSet<&'static str>,
}

impl Probes {
    fn due(&self, provider: AgentProvider) -> bool {
        let key = provider.name();
        if self.asking.contains(key) {
            return false;
        }
        let listed_at = self.listed.get(key).map(|(at, _)| *at);
        let asked_at = self.asked.get(key).copied();
        match (listed_at, asked_at) {
            (_, None) => true,
            (Some(listed), Some(asked)) if listed >= asked => listed.elapsed() >= PROBE_AGAIN,
            (_, Some(asked)) => asked.elapsed() >= PROBE_RETRY,
        }
    }
}

/// Where agents are found and where the Z.ai key lives.
#[derive(Debug)]
pub(crate) struct Agents {
    /// Holds `token` (a Z.ai API key) and `claude/`, the Claude Code config
    /// folder of Z.ai threads.
    zai: PathBuf,
    /// The Claude Code config folder the server's settings name for new
    /// Claude threads, over its environment.
    claude_home: Option<PathBuf>,
    /// The models the agents listed.
    probes: Arc<Mutex<Probes>>,
    /// The program that serves Atur's tools to agents, and the server's
    /// socket, which it connects to.
    tools: std::sync::OnceLock<(PathBuf, PathBuf)>,
    /// The server is stopping: no agent starts any more.
    stopping: std::sync::atomic::AtomicBool,
    /// A stand-in for every agent, in tests.
    #[cfg(test)]
    pub(crate) fake: Mutex<Option<AgentSpec>>,
    /// Where tests keep stand-in session files.
    #[cfg(test)]
    pub(crate) places: Mutex<Option<super::discover::Places>>,
}

impl Agents {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            zai: root.join("zai"),
            claude_home: None,
            probes: Arc::default(),
            tools: std::sync::OnceLock::new(),
            stopping: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fake: Mutex::default(),
            #[cfg(test)]
            places: Mutex::default(),
        }
    }

    pub(super) fn stop_starting(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn offer_tools(&self, program: PathBuf, socket: PathBuf) {
        let _ = self.tools.set((program, socket));
    }

    /// Gives the agent of `thread` Atur's own tools, beside the MCP servers
    /// the user set up. Says what is wrong when they are missing.
    pub(crate) fn add_tools(
        &self,
        spec: &mut AgentSpec,
        thread: muxy_protocol::SessionId,
    ) -> Option<String> {
        let (program, socket) = self.tools.get()?;
        if spec.kind == atur_agent::AgentKind::Acp {
            return None;
        }
        if !program.is_file() {
            return Some(format!(
                "The agent runs without Atur's tools, so it can't start or prompt other threads: {} is missing",
                program.display()
            ));
        }
        spec.tools = Some(atur_agent::ToolServer {
            name: muxy_protocol::AGENT_TOOLS_SERVER.to_owned(),
            program: program.to_string_lossy().into_owned(),
            args: vec!["mcp".to_owned()],
            env: vec![
                (
                    muxy_protocol::AGENT_TOOLS_THREAD_VARIABLE.to_owned(),
                    format!("{:x}", thread.get()),
                ),
                (
                    muxy_protocol::AGENT_TOOLS_SOCKET_VARIABLE.to_owned(),
                    socket.to_string_lossy().into_owned(),
                ),
            ],
            allowed: muxy_protocol::AGENT_TOOLS_ALLOWED
                .map(str::to_owned)
                .to_vec(),
            // With full access nothing asks.
            asked: if spec.access == Access::Full && !spec.plan {
                Vec::new()
            } else {
                muxy_protocol::AGENT_TOOLS_ASKED.map(str::to_owned).to_vec()
            },
        });
        None
    }

    pub(crate) fn set_claude_home(&mut self, folder: Option<PathBuf>) {
        self.claude_home = folder;
    }

    /// Where a new thread of `provider` keeps its sessions: the settings'
    /// Claude folder for Claude, else what the server's environment says.
    pub(crate) fn default_home(&self, provider: AgentProvider) -> Option<AgentHome> {
        if provider == AgentProvider::Claude
            && let Some(folder) = &self.claude_home
        {
            return Some(AgentHome::Folder(folder.clone()));
        }
        home_variable(provider).map(AgentHome::of_server)
    }

    #[cfg(test)]
    fn faked(&self) -> Option<AgentSpec> {
        self.fake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn options(&self) -> Vec<AgentOption> {
        self.probe();
        PROVIDERS
            .into_iter()
            .map(|provider| {
                let models = ordered(
                    provider,
                    &self
                        .listed(provider)
                        .unwrap_or_else(|| builtin_models(provider)),
                );
                let commands = self
                    .probes()
                    .commands
                    .get(provider.name())
                    .cloned()
                    .unwrap_or_default();
                match self.check(provider) {
                    Ok(()) => AgentOption {
                        provider,
                        available: true,
                        reason: None,
                        models,
                        commands,
                        plan: plan_supported(provider),
                        history: AgentHistory {
                            rewind: rewind_supported(provider),
                            fork: rewind_supported(provider),
                        },
                    },
                    Err(reason) => AgentOption {
                        provider,
                        available: false,
                        reason: Some(reason),
                        models,
                        commands,
                        plan: plan_supported(provider),
                        history: AgentHistory {
                            rewind: rewind_supported(provider),
                            fork: rewind_supported(provider),
                        },
                    },
                }
            })
            .collect()
    }

    fn probes(&self) -> std::sync::MutexGuard<'_, Probes> {
        self.probes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `models` as what `provider` listed, in tests.
    #[cfg(test)]
    pub(crate) fn seed(&self, provider: AgentProvider, models: Vec<ModelInfo>) {
        self.probes()
            .listed
            .insert(provider.name(), (Instant::now(), models));
    }

    /// The models `provider` listed, if it did.
    fn listed(&self, provider: AgentProvider) -> Option<Vec<ModelInfo>> {
        self.probes()
            .listed
            .get(provider.name())
            .map(|(_, models)| models.clone())
    }

    /// Asks the agents that are installed for their models, in the
    /// background, unless they answered lately.
    pub(crate) fn probe(&self) {
        if cfg!(test) {
            // Tests don't start the computer's agents.
            return;
        }
        for provider in PROBED {
            if self.check(provider).is_err() {
                continue;
            }
            {
                let mut probes = self.probes();
                if !probes.due(provider) {
                    continue;
                }
                probes.asking.insert(provider.name());
                probes.asked.insert(provider.name(), Instant::now());
            }
            let spec = self.spec_for(
                provider,
                std::env::temp_dir(),
                &ThreadSettings::default(),
                None,
                self.default_home(provider),
            );
            let probes = Arc::clone(&self.probes);
            let started = spec.and_then(|spec| {
                std::thread::Builder::new()
                    .name("agent-models".to_owned())
                    .spawn(move || {
                        // A panic must not leave the agent marked as being asked.
                        let listed = std::panic::catch_unwind(|| {
                            atur_agent::list_models(&spec, PROBE_TIMEOUT)
                        })
                        .unwrap_or_else(|_| Err(std::io::Error::other("listing panicked")));
                        let mut probes = probes.lock().unwrap_or_else(PoisonError::into_inner);
                        probes.asking.remove(provider.name());
                        match listed {
                            Ok(listing) if !listing.models.is_empty() => {
                                log::info!(
                                    "{} lists {} models and {} commands",
                                    provider.name(),
                                    listing.models.len(),
                                    listing.commands.len()
                                );
                                probes
                                    .listed
                                    .insert(provider.name(), (Instant::now(), listing.models));
                                probes.commands.insert(
                                    provider.name(),
                                    super::convert::commands(listing.commands),
                                );
                            }
                            Ok(_) => log::warn!("{} listed no models", provider.name()),
                            Err(error) => {
                                log::warn!("{} did not list its models: {error}", provider.name());
                            }
                        }
                    })
                    .map_err(|error| ServerError::new(ErrorCode::SpawnFailed, error.to_string()))
            });
            if let Err(error) = started {
                log::warn!(
                    "could not ask {} for its models: {error:?}",
                    provider.name()
                );
                self.probes().asking.remove(provider.name());
            }
        }
    }

    /// Refuses settings the agent didn't list: plan mode where it has none,
    /// a model it lacks, unless the thread has it already, or an effort or
    /// fast mode its model lacks. Agents that haven't listed their models take anything.
    pub(crate) fn check_settings(
        &self,
        provider: AgentProvider,
        current: Option<&ThreadSettings>,
        settings: &ThreadSettings,
    ) -> Result<(), ServerError> {
        if settings.plan && !plan_supported(provider) {
            return Err(ServerError::new(
                ErrorCode::Unsupported,
                format!("{} has no plan mode", provider.name()),
            ));
        }
        let Some(models) = self.listed(provider) else {
            return Ok(());
        };
        check_settings(provider, &models, current, settings)
    }

    pub(crate) fn any_available(&self) -> bool {
        PROVIDERS
            .into_iter()
            .any(|provider| self.check(provider).is_ok())
    }

    pub(crate) fn ensure(&self, provider: AgentProvider) -> Result<(), ServerError> {
        self.check(provider)
            .map_err(|reason| ServerError::new(ErrorCode::SpawnFailed, reason))
    }

    fn check(&self, provider: AgentProvider) -> Result<(), String> {
        #[cfg(test)]
        if self.faked().is_some() {
            return Ok(());
        }
        let program = program_name(provider).ok_or("this server can't run that agent")?;
        find_program(program).ok_or_else(|| format!("{program} is not installed"))?;
        if provider == AgentProvider::Zai && self.zai_token().is_none() {
            return Err(format!(
                "put a Z.ai API key in {}",
                self.zai.join("token").display()
            ));
        }
        Ok(())
    }

    fn zai_token(&self) -> Option<String> {
        let token = fs::read_to_string(self.zai.join("token")).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    /// The command a terminal runs to continue a thread's agent session.
    pub(crate) fn terminal_command(&self, handing: &super::Handing) -> Result<String, ServerError> {
        #[cfg(test)]
        if self.faked().is_some() {
            // The stand-in agent has no terminal interface.
            return Ok("true".to_owned());
        }
        let zai_env;
        let token = self.zai.join("token");
        // A thread started here inherited the server's environment.
        let home = handing.home.clone().unwrap_or_else(|| {
            AgentHome::of_server(home_variable(handing.provider).unwrap_or_default())
        });
        let zai = if handing.provider == AgentProvider::Zai {
            self.ensure(AgentProvider::Zai)?;
            zai_env = AgentSpec::zai(PathBuf::new(), "", &self.zai.join("claude")).env;
            Some(super::handoff::Zai {
                env: &zai_env,
                token: &token,
            })
        } else {
            None
        };
        super::handoff::command(&super::handoff::Resume {
            provider: handing.provider,
            agent_session: &handing.agent_session,
            model: handing.model.as_deref(),
            access: handing.access,
            plan: handing.plan,
            home: &home,
            zai,
        })
        .ok_or_else(|| {
            ServerError::new(
                ErrorCode::Unsupported,
                format!(
                    "{} can't continue a conversation in a terminal",
                    handing.provider.name()
                ),
            )
        })
    }

    /// Where a terminal's agent keeps its sessions.
    pub(crate) fn session_places(
        &self,
        agent: Option<&super::process::AgentProcess>,
    ) -> super::discover::Places {
        #[cfg(test)]
        if let Some(places) = self
            .places
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return places;
        }
        let zai = self.zai.join("claude");
        agent
            .map(|agent| super::discover::Places::of_process(agent, &zai))
            .filter(|places| !places.claude.is_empty() || places.codex.is_some())
            .unwrap_or_else(|| {
                let mut places = super::discover::Places::of_server(&zai);
                if let Some(folder) = &self.claude_home
                    && !places.claude.iter().any(|place| &place.folder == folder)
                {
                    places.claude.insert(
                        0,
                        super::discover::ClaudePlace {
                            provider: AgentProvider::Claude,
                            home: AgentHome::Folder(folder.clone()),
                            folder: folder.clone(),
                        },
                    );
                }
                places
            })
    }

    /// The command line for a thread's agent.
    pub(crate) fn spec(
        &self,
        provider: AgentProvider,
        directory: PathBuf,
        settings: &ThreadSettings,
        resume: Option<String>,
        home: Option<AgentHome>,
    ) -> Result<AgentSpec, ServerError> {
        self.ensure(provider)?;
        #[cfg(test)]
        if let Some(mut spec) = self.faked() {
            spec.cwd = directory;
            spec.resume = resume;
            return Ok(spec);
        }
        let mut spec = self.spec_for(provider, directory, settings, resume, home)?;
        if provider == AgentProvider::Codex {
            let models = self
                .listed(provider)
                .unwrap_or_else(|| builtin_models(provider));
            spec.service_tier = service_tier(&models, settings);
        }
        Ok(spec)
    }

    /// The command line for `provider`, without what depends on its listed
    /// models.
    fn spec_for(
        &self,
        provider: AgentProvider,
        directory: PathBuf,
        settings: &ThreadSettings,
        resume: Option<String>,
        home: Option<AgentHome>,
    ) -> Result<AgentSpec, ServerError> {
        let mut spec = match provider {
            AgentProvider::Claude => AgentSpec::claude(directory),
            AgentProvider::Codex => AgentSpec::codex(directory),
            AgentProvider::Antigravity => AgentSpec::antigravity(directory),
            AgentProvider::Zai => {
                let token = self.zai_token().unwrap_or_default();
                let config = self.zai.join("claude");
                fs::create_dir_all(&config).map_err(|error| {
                    ServerError::new(
                        ErrorCode::SpawnFailed,
                        format!("Z.ai config folder: {error}"),
                    )
                })?;
                AgentSpec::zai(directory, &token, &config)
            }
            _ => {
                return Err(ServerError::new(
                    ErrorCode::Unsupported,
                    "this server can't run that agent",
                ));
            }
        };
        // The server may have started with a shorter PATH than a login shell.
        if let Some(path) = find_program(&spec.program) {
            spec.program = path.to_string_lossy().into_owned();
        }
        if let Some(path) = full_path(
            &std::env::var_os("PATH").unwrap_or_default(),
            crate::exec::login_path(),
        ) {
            spec.env.push(("PATH".to_owned(), path));
        }
        spec.model.clone_from(&settings.model);
        spec.effort.clone_from(&settings.effort);
        // Only Claude Code has a fast mode.
        spec.fast = settings.fast && spec.kind == atur_agent::AgentKind::Claude;
        spec.resume = resume;
        spec.plan = settings.plan;
        // The config folder a terminal's agent used, which can differ from
        // the server's environment; Z.ai has its own.
        apply_home(&mut spec, provider, home);
        spec.access = match settings.access {
            AgentAccess::Ask => Access::Ask,
            AgentAccess::AcceptEdits => Access::AcceptEdits,
            AgentAccess::Full => Access::Full,
            AgentAccess::Unrecognized(_) => {
                return Err(ServerError::new(
                    ErrorCode::Unsupported,
                    "unknown access level",
                ));
            }
        };
        Ok(spec)
    }
}

/// The model `settings` choose, or the agent's default.
fn chosen<'a>(models: &'a [ModelInfo], settings: &ThreadSettings) -> Option<&'a ModelInfo> {
    match &settings.model {
        Some(id) => models.iter().find(|model| &model.id == id),
        None => models.iter().find(|model| model.default),
    }
}

/// The Codex service tier a turn asks for: the fast one when fast mode is
/// on, the standard one when the model has others, else none.
fn service_tier(models: &[ModelInfo], settings: &ThreadSettings) -> Option<String> {
    let model = chosen(models, settings)?;
    if settings.fast
        && let Some(tier) = fast_tier(model)
    {
        return Some(tier.to_owned());
    }
    // Only a standard tier the model lists; otherwise Codex keeps its own.
    model
        .service_tiers
        .iter()
        .any(|tier| tier == CODEX_STANDARD_TIER)
        .then(|| CODEX_STANDARD_TIER.to_owned())
}

fn check_settings(
    provider: AgentProvider,
    models: &[ModelInfo],
    current: Option<&ThreadSettings>,
    settings: &ThreadSettings,
) -> Result<(), ServerError> {
    let refuse = |message: String| Err(ServerError::new(ErrorCode::BadRequest, message));
    let kept = current.is_some_and(|current| current.model == settings.model);
    let Some(model) = chosen(models, settings) else {
        return match &settings.model {
            // A model the thread had before the agent stopped listing it:
            // an effort some model takes, and no Codex fast mode, whose
            // tier is unknown.
            Some(id) if kept => {
                if let Some(effort) = &settings.effort
                    && !models
                        .iter()
                        .any(|model| model.efforts.iter().any(|offered| offered == effort))
                {
                    return refuse(format!("{} has no {effort} effort", provider.name()));
                }
                if settings.fast && provider == AgentProvider::Codex {
                    return refuse(format!("{id} has no fast mode"));
                }
                Ok(())
            }
            Some(id) => refuse(format!("{} has no model {id}", provider.name())),
            None => Ok(()),
        };
    };
    if let Some(effort) = &settings.effort
        && !model.efforts.iter().any(|offered| offered == effort)
    {
        return refuse(format!("{} has no {effort} effort", model.label));
    }
    if settings.fast && !offered(provider, model).fast {
        return refuse(format!("{} has no fast mode", model.label));
    }
    Ok(())
}

/// Gives the agent the config folder its session lives in: the variable set
/// to a named folder, or removed for the default, whatever the server's
/// environment says. `None` leaves the server's environment as it is.
fn apply_home(spec: &mut AgentSpec, provider: AgentProvider, home: Option<AgentHome>) {
    if let (Some(variable), Some(home)) = (home_variable(provider), home) {
        match home {
            AgentHome::Folder(folder) => spec
                .env
                .push((variable.to_owned(), folder.to_string_lossy().into_owned())),
            AgentHome::Default => spec.env_remove.push(variable.to_owned()),
        }
    }
}

/// The variable naming where `provider` keeps its config and sessions; Z.ai
/// always uses its own folder.
pub(super) fn home_variable(provider: AgentProvider) -> Option<&'static str> {
    match provider {
        AgentProvider::Claude => Some("CLAUDE_CONFIG_DIR"),
        AgentProvider::Codex => Some("CODEX_HOME"),
        _ => None,
    }
}

fn program_name(provider: AgentProvider) -> Option<&'static str> {
    match provider {
        AgentProvider::Claude | AgentProvider::Zai => Some("claude"),
        AgentProvider::Codex => Some("codex"),
        AgentProvider::Antigravity => Some("agy"),
        _ => None,
    }
}

/// The `PATH` for an agent when the server's own lacks folders of the login
/// shell's, as when the app was opened from the Dock: the agent and its tools
/// (`node`, `gh`, MCP servers) are found as in a terminal. `None` keeps the
/// server's.
fn full_path(inherited: &std::ffi::OsStr, login: Option<&str>) -> Option<String> {
    let login = login?;
    let inherited: Vec<_> = std::env::split_paths(inherited).collect();
    if std::env::split_paths(login).all(|dir| inherited.contains(&dir)) {
        return None;
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(login).chain(inherited) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()?.into_string().ok()
}

/// Finds `program` on `PATH`, then where installers put agents, then on the
/// login shell's `PATH`, which version managers such as mise extend.
fn find_program(program: &str) -> Option<PathBuf> {
    let home = std::env::home_dir();
    let extra = [
        ".local/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".cargo/bin",
        ".claude/local",
    ]
    .into_iter()
    .filter_map(|dir| home.as_ref().map(|home| home.join(dir)));
    let system = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
        .into_iter()
        .map(PathBuf::from);
    std::env::var_os("PATH")
        .map_or_default(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .into_iter()
        .chain(extra)
        .chain(system)
        // Asked last: it starts a shell the first time.
        .chain(
            std::iter::once_with(crate::exec::login_path)
                .flatten()
                .flat_map(std::env::split_paths),
        )
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_models() -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "gpt-6-luna".to_owned(),
                label: "GPT-6-Luna".to_owned(),
                efforts: vec!["low".to_owned(), "max".to_owned()],
                default: true,
                service_tiers: vec!["flex".to_owned(), "priority".to_owned()],
                ..ModelInfo::default()
            },
            ModelInfo {
                id: "gpt-5.6-terra".to_owned(),
                label: "GPT-5.6-Terra".to_owned(),
                efforts: vec!["low".to_owned()],
                ..ModelInfo::default()
            },
        ]
    }

    fn settings(model: Option<&str>, effort: Option<&str>, fast: bool) -> ThreadSettings {
        ThreadSettings {
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            fast,
            access: AgentAccess::Ask,
            plan: false,
        }
    }

    /// Only what the agent listed is taken; a model the thread already
    /// has stays, so its effort can still change.
    #[test]
    fn settings_are_checked_against_the_listed_models() {
        let models = codex_models();
        let codex = AgentProvider::Codex;
        let ok = |current: Option<&ThreadSettings>, new: ThreadSettings| {
            check_settings(codex, &models, current, &new).is_ok()
        };
        assert!(ok(None, settings(None, None, false)));
        assert!(ok(None, settings(Some("gpt-6-luna"), Some("max"), true)));
        // The default model's effort and fast mode.
        assert!(ok(None, settings(None, Some("low"), true)));
        assert!(!ok(None, settings(Some("gpt-9"), None, false)));
        assert!(!ok(
            None,
            settings(Some("gpt-5.6-terra"), Some("max"), false)
        ));
        assert!(!ok(None, settings(Some("gpt-5.6-terra"), None, true)));
        let old = settings(Some("gpt-4"), None, false);
        assert!(ok(Some(&old), settings(Some("gpt-4"), Some("max"), false)));
        let error = check_settings(codex, &models, None, &settings(Some("gpt-9"), None, false))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::BadRequest);
    }

    /// Fast mode asks for the model's fast tier; off, the standard one,
    /// and nothing for a model without tiers.
    #[test]
    fn codex_fast_mode_is_its_fast_service_tier() {
        let models = codex_models();
        assert_eq!(
            service_tier(&models, &settings(None, None, true)).as_deref(),
            Some("priority")
        );
        // Off: the standard tier only where the model lists it.
        assert_eq!(
            service_tier(&models, &settings(Some("gpt-6-luna"), None, false)),
            None
        );
        let mut standard = models.clone();
        standard[0].service_tiers.push("default".to_owned());
        assert_eq!(
            service_tier(&standard, &settings(None, None, false)).as_deref(),
            Some("default")
        );
        assert_eq!(
            service_tier(&models, &settings(Some("gpt-5.6-terra"), None, true)),
            None
        );
        let offered = ordered(AgentProvider::Codex, &models);
        assert!(offered[0].fast && !offered[1].fast);
    }

    #[test]
    fn a_listed_agent_is_asked_again_after_an_hour_or_a_failure() {
        let mut probes = Probes::default();
        let codex = AgentProvider::Codex;
        assert!(probes.due(codex));
        probes.asking.insert(codex.name());
        assert!(!probes.due(codex));
        probes.asking.clear();
        let now = Instant::now();
        // Failed just now: not again before the retry.
        probes.asked.insert(codex.name(), now);
        assert!(!probes.due(codex));
        if let Some(earlier) = now.checked_sub(PROBE_RETRY) {
            probes.asked.insert(codex.name(), earlier);
            assert!(probes.due(codex));
        }
        // Listed: not again before the hour.
        probes.asked.insert(codex.name(), now);
        probes.listed.insert(codex.name(), (now, Vec::new()));
        assert!(!probes.due(codex));
        if let Some(earlier) = now.checked_sub(PROBE_AGAIN) {
            probes.asked.insert(codex.name(), earlier);
            probes.listed.insert(codex.name(), (earlier, Vec::new()));
            assert!(probes.due(codex));
        }
    }

    /// Once Codex listed its models, the agents serve them, check settings
    /// against them and pick the tier from them.
    #[test]
    fn listed_models_are_served_and_checked() {
        let root = std::env::temp_dir().join("atur-agents-listed");
        let agents = Agents::new(&root);
        let codex = AgentProvider::Codex;
        assert!(
            agents
                .check_settings(codex, None, &settings(Some("gpt-9"), None, false))
                .is_ok()
        );
        agents.seed(codex, codex_models());
        assert!(
            agents
                .check_settings(codex, None, &settings(Some("gpt-9"), None, false))
                .is_err()
        );
        let option = agents
            .options()
            .into_iter()
            .find(|option| option.provider == codex)
            .unwrap();
        let ids: Vec<_> = option
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["gpt-6-luna", "gpt-5.6-terra"]);
        // A kept model the agent no longer lists: efforts it never offered and
        // Codex fast mode are refused.
        let old = settings(Some("gpt-4"), None, false);
        assert!(
            agents
                .check_settings(
                    codex,
                    Some(&old),
                    &settings(Some("gpt-4"), Some("low"), false)
                )
                .is_ok()
        );
        assert!(
            agents
                .check_settings(
                    codex,
                    Some(&old),
                    &settings(Some("gpt-4"), Some("ultra"), false)
                )
                .is_err()
        );
        assert!(
            agents
                .check_settings(codex, Some(&old), &settings(Some("gpt-4"), None, true))
                .is_err()
        );
    }

    #[test]
    fn claude_models_carry_their_default_effort() {
        let offered = ordered(
            AgentProvider::Claude,
            &builtin_models(AgentProvider::Claude),
        );
        assert_eq!(offered[0].id, "claude-opus-5-5");
        assert_eq!(offered[0].default_effort.as_deref(), Some("medium"));
        let sonnet = offered
            .iter()
            .find(|model| model.id.contains("sonnet"))
            .unwrap();
        assert_eq!(sonnet.default_effort.as_deref(), Some("high"));
    }

    /// The settings' Claude folder wins over the server's environment for
    /// new Claude threads and is searched for sessions; other agents keep
    /// the environment's.
    #[test]
    fn the_settings_claude_folder_is_used_for_new_claude_threads() {
        let root = std::env::temp_dir().join("atur-agents-home");
        let mut agents = Agents::new(&root);
        agents.set_claude_home(Some(PathBuf::from("/home/me/.claude-hub")));
        assert_eq!(
            agents.default_home(AgentProvider::Claude),
            Some(AgentHome::Folder(PathBuf::from("/home/me/.claude-hub")))
        );
        assert_eq!(
            agents.default_home(AgentProvider::Codex),
            Some(AgentHome::of_server("CODEX_HOME"))
        );
        assert_eq!(agents.default_home(AgentProvider::Antigravity), None);
        let places = agents.session_places(None);
        assert_eq!(
            places.claude.first().map(|place| place.folder.clone()),
            Some(PathBuf::from("/home/me/.claude-hub"))
        );
        let mut claude = AgentSpec::claude(PathBuf::from("/work"));
        apply_home(
            &mut claude,
            AgentProvider::Claude,
            agents.default_home(AgentProvider::Claude),
        );
        assert_eq!(
            claude.env,
            [(
                "CLAUDE_CONFIG_DIR".to_owned(),
                "/home/me/.claude-hub".to_owned()
            )]
        );
    }

    #[test]
    fn an_agent_gets_the_login_shells_path_when_the_servers_is_shorter() {
        let system = std::ffi::OsStr::new("/usr/bin:/bin");
        assert_eq!(
            full_path(system, Some("/home/me/shims:/usr/bin")).as_deref(),
            Some("/home/me/shims:/usr/bin:/bin")
        );
        // A server started from a terminal keeps its own order.
        assert_eq!(full_path(system, Some("/bin:/usr/bin")), None);
        assert_eq!(full_path(system, None), None);
    }

    #[test]
    fn a_default_home_unsets_the_variable_and_a_folder_sets_it() {
        let mut claude = AgentSpec::claude(PathBuf::from("/work"));
        apply_home(&mut claude, AgentProvider::Claude, Some(AgentHome::Default));
        assert_eq!(claude.env_remove, ["CLAUDE_CONFIG_DIR"]);
        assert!(claude.env.is_empty());
        let mut codex = AgentSpec::codex(PathBuf::from("/work"));
        apply_home(
            &mut codex,
            AgentProvider::Codex,
            Some(AgentHome::Folder(PathBuf::from("/c"))),
        );
        assert_eq!(codex.env, [("CODEX_HOME".to_owned(), "/c".to_owned())]);
        // Z.ai keeps its own folder; a thread started here, the server's.
        let mut zai = AgentSpec::claude(PathBuf::from("/work"));
        apply_home(&mut zai, AgentProvider::Zai, Some(AgentHome::Default));
        apply_home(&mut zai, AgentProvider::Claude, None);
        assert!(zai.env.is_empty() && zai.env_remove.is_empty());
    }
}
