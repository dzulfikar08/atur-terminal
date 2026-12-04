//! Moving a conversation between a thread and a terminal: the command that
//! continues a thread's agent session in the agent's own interface.

use std::path::Path;

use atur_agent::Access;

use super::discover::AgentHome;
use muxy_protocol::{AgentAccess, AgentProvider};

/// Whether the agent's own interface can continue a thread's session.
/// Antigravity's CLI can't resume an ACP session, so its threads stay
/// threads.
pub(crate) fn resumes_in_terminal(provider: AgentProvider) -> bool {
    matches!(
        provider,
        AgentProvider::Claude | AgentProvider::Codex | AgentProvider::Zai
    )
}

/// What a terminal needs to continue a thread.
#[derive(Debug)]
pub(crate) struct Resume<'a> {
    pub(crate) provider: AgentProvider,
    pub(crate) agent_session: &'a str,
    pub(crate) model: Option<&'a str>,
    pub(crate) access: AgentAccess,
    /// The thread is in plan mode. Claude keeps it through its `plan`
    /// permission mode, which wins over `access`; Codex has no such start, so
    /// the thread's own checks refuse the handoff before it gets here.
    pub(crate) plan: bool,
    /// Where the thread's agent kept its session: `CLAUDE_CONFIG_DIR` for
    /// Claude, `CODEX_HOME` for Codex. Always stated, set or unset, because
    /// the user's shell may name another folder than the thread's agent had.
    pub(crate) home: &'a AgentHome,
    /// For Z.ai: the environment of its threads without the token, and the
    /// file that holds the token.
    pub(crate) zai: Option<Zai<'a>>,
}

#[derive(Debug)]
pub(crate) struct Zai<'a> {
    pub(crate) env: &'a [(String, String)],
    pub(crate) token: &'a Path,
}

/// The command line typed into the terminal, without its Enter, or `None`
/// for an agent that can't resume there.
///
/// Every argument is quoted for a POSIX shell. The quoting also reads right
/// in fish (whose single quotes only treat `\\` and `\'` specially, and no
/// argument here holds a backslash unless a path does); nushell users get a
/// command their shell doesn't parse, and can run it under `sh`.
///
/// The Z.ai token never appears in the command, so it stays out of the
/// shell's history and the terminal's scrollback: `sh` reads it from its file
/// when the command runs.
pub(crate) fn command(resume: &Resume<'_>) -> Option<String> {
    let access = match resume.access {
        AgentAccess::Ask => Access::Ask,
        AgentAccess::AcceptEdits => Access::AcceptEdits,
        AgentAccess::Full => Access::Full,
        AgentAccess::Unrecognized(_) => return None,
    };
    let mut words: Vec<String> = Vec::new();
    match resume.provider {
        AgentProvider::Claude | AgentProvider::Zai => {
            let mut claude = vec![
                "--resume".to_owned(),
                resume.agent_session.to_owned(),
                "--permission-mode".to_owned(),
                if resume.plan {
                    "plan"
                } else {
                    access.claude_permission_mode()
                }
                .to_owned(),
            ];
            if let Some(model) = resume.model {
                claude.extend(["--model".to_owned(), model.to_owned()]);
            }
            match (resume.provider, &resume.zai) {
                (AgentProvider::Zai, Some(zai)) => {
                    words.push("env".to_owned());
                    words.extend(
                        zai.env
                            .iter()
                            .filter(|(key, _)| key != TOKEN)
                            .map(|(key, value)| format!("{key}={value}")),
                    );
                    words.extend([
                        "sh".to_owned(),
                        "-c".to_owned(),
                        format!(
                            "{TOKEN}=\"$(cat \"$1\")\" && export {TOKEN} && shift && exec \"$0\" \"$@\""
                        ),
                        "claude".to_owned(),
                        zai.token.to_string_lossy().into_owned(),
                    ]);
                }
                (AgentProvider::Zai, None) => return None,
                _ => {
                    words.extend(env_words("CLAUDE_CONFIG_DIR", resume.home));
                    words.push("claude".to_owned());
                }
            }
            words.extend(claude);
        }
        AgentProvider::Codex => {
            let (approval, sandbox) = access.codex_policy();
            // Codex's shared background server would keep the thread open
            // after the terminal ends, and the thread's own Codex couldn't
            // take it back ("already has an active writer").
            words.extend(env_words("CODEX_HOME", resume.home));
            words.extend(
                [
                    "codex",
                    "resume",
                    "--no-daemon",
                    "-a",
                    approval,
                    "-s",
                    sandbox,
                ]
                .map(str::to_owned),
            );
            if let Some(model) = resume.model {
                words.extend(["-m".to_owned(), model.to_owned()]);
            }
            words.push(resume.agent_session.to_owned());
        }
        _ => return None,
    }
    Some(
        words
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// `env` with `variable` set to the folder, or removed for the default (a
/// Claude Code given `~/.claude` by name reads another global config than
/// one given nothing). `env -u` works in GNU and BSD `env`.
fn env_words(variable: &str, home: &AgentHome) -> Vec<String> {
    match home {
        AgentHome::Folder(folder) => vec![
            "env".to_owned(),
            format!("{variable}={}", folder.to_string_lossy()),
        ],
        AgentHome::Default => vec!["env".to_owned(), "-u".to_owned(), variable.to_owned()],
    }
}

/// The variable Z.ai's token goes in.
const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";

/// `word` as one argument of a POSIX shell: as it is when that is safe,
/// otherwise in single quotes.
fn quote(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    static HUB: std::sync::LazyLock<AgentHome> =
        std::sync::LazyLock::new(|| AgentHome::Folder(PathBuf::from("/home/a/.agent hub")));

    fn resume(provider: AgentProvider) -> Resume<'static> {
        Resume {
            provider,
            agent_session: "0199a2b4-ed76",
            model: None,
            access: AgentAccess::Ask,
            plan: false,
            home: &HUB,
            zai: None,
        }
    }

    /// Runs `command` in `sh` with `claude` and `codex` stand-ins that print
    /// their arguments and the Z.ai variables, one per line. The shell names
    /// a config folder of its own, as a user's `.zshrc` may.
    fn run(command: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bin =
            std::env::temp_dir().join(format!("atur-handoff-bin-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&bin).unwrap();
        for program in ["claude", "codex"] {
            let path = bin.join(program);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho {program}\nfor a in \"$@\"; do echo \"[$a]\"; done\necho \"token=${{ANTHROPIC_AUTH_TOKEN-unset}} url=${{ANTHROPIC_BASE_URL-unset}} config=${{CLAUDE_CONFIG_DIR-unset}}\"\n"
                ),
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let output = std::process::Command::new("sh")
            .args(["-c", command])
            .env("PATH", path)
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("ANTHROPIC_BASE_URL")
            .env("CLAUDE_CONFIG_DIR", "/shell/hub")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&bin);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn claude_and_codex_resume_with_the_threads_model_and_access() {
        let mut claude = resume(AgentProvider::Claude);
        claude.model = Some("opus[1m]");
        claude.access = AgentAccess::Full;
        assert_eq!(
            command(&claude).unwrap(),
            "env 'CLAUDE_CONFIG_DIR=/home/a/.agent hub' claude --resume 0199a2b4-ed76 --permission-mode bypassPermissions --model 'opus[1m]'"
        );
        let mut codex = resume(AgentProvider::Codex);
        codex.model = Some("gpt-5.5");
        assert_eq!(
            command(&codex).unwrap(),
            "env 'CODEX_HOME=/home/a/.agent hub' codex resume --no-daemon -a on-request -s workspace-write -m gpt-5.5 0199a2b4-ed76"
        );
        assert_eq!(command(&resume(AgentProvider::Antigravity)), None);
        assert!(!resumes_in_terminal(AgentProvider::Antigravity));
        // Without its token file Z.ai can't run.
        assert_eq!(command(&resume(AgentProvider::Zai)), None);
    }

    #[test]
    fn plan_mode_follows_a_claude_thread_into_the_terminal() {
        let mut claude = resume(AgentProvider::Claude);
        claude.access = AgentAccess::Full;
        claude.plan = true;
        assert_eq!(
            command(&claude).unwrap(),
            "env 'CLAUDE_CONFIG_DIR=/home/a/.agent hub' claude --resume 0199a2b4-ed76 --permission-mode plan"
        );
    }

    #[test]
    fn arguments_reach_the_agent_whole() {
        let mut claude = resume(AgentProvider::Claude);
        claude.model = Some("it's a [model] $HOME");
        let output = run(&command(&claude).unwrap());
        assert!(output.contains("[it's a [model] $HOME]"), "{output}");
        // The folder the thread's Claude Code used, whatever the shell says.
        assert!(output.contains("config=/home/a/.agent hub"), "{output}");
    }

    /// A thread's Claude Code that had no `CLAUDE_CONFIG_DIR` used
    /// `~/.claude.json`; naming `~/.claude` would read another config.
    #[test]
    fn the_default_folder_is_kept_by_leaving_the_variable_unset() {
        let mut claude = resume(AgentProvider::Claude);
        claude.home = &AgentHome::Default;
        let line = command(&claude).unwrap();
        assert!(
            line.starts_with("env -u CLAUDE_CONFIG_DIR claude --resume"),
            "{line}"
        );
        assert!(run(&line).contains("config=unset"));
        let mut codex = resume(AgentProvider::Codex);
        codex.home = &AgentHome::Default;
        assert!(
            command(&codex)
                .unwrap()
                .starts_with("env -u CODEX_HOME codex resume")
        );
    }

    #[test]
    fn zai_reads_its_token_when_it_runs_and_never_shows_it() {
        let folder =
            std::env::temp_dir().join(format!("atur-handoff-zai-{} it's", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let token = folder.join("token");
        std::fs::write(&token, "secret-token\n").unwrap();
        let spec = atur_agent::AgentSpec::zai(PathBuf::from("/work"), "secret-token", &folder);
        let mut zai = resume(AgentProvider::Zai);
        zai.zai = Some(Zai {
            env: &spec.env,
            token: &token,
        });
        let line = command(&zai).unwrap();
        assert!(!line.contains("secret-token"), "{line}");
        let output = run(&line);
        assert!(
            output.starts_with("claude\n[--resume]\n[0199a2b4-ed76]\n"),
            "{output}"
        );
        assert!(
            output.contains("token=secret-token url=https://api.z.ai/api/anthropic"),
            "{output}"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }
}
