//! Atur's tools as an agent gets them: a real server starts a stand-in for
//! Claude Code, and the test runs the MCP server from its command line.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use muxy_client::Client;
use muxy_protocol::{
    AgentAccess, AgentProvider, OperationId, PromptOrigin, ServerPath, SessionId, StartThread,
    ThreadEvent, ThreadRecord,
};
use serde_json::{Value, json};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Notes its arguments, one a line, and answers every prompt; one with
/// `HOLD-IT` only once `$ATUR_TEST_DIR/go` exists.
const CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$ATUR_TEST_DIR/args.$$"
while read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
      case "$line" in *HOLD-IT*) while [ ! -e "$ATUR_TEST_DIR/go" ]; do sleep 0.05; done ;; esac
      echo '{"type":"assistant","uuid":"u1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"The answer is 42."}]},"parent_tool_use_id":null}'
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
"#;

struct Server {
    directory: tempfile::TempDir,
}

impl Server {
    fn start() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("atur-tools-")
            .tempdir_in("/tmp")?;
        let server = Self { directory };
        let bin = server.path().join("bin");
        std::fs::create_dir(&bin)?;
        let written = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(CLAUDE)
            .arg(bin.join("claude"))
            .status()?;
        assert!(written.success());
        server.launch(|command| {
            command
                .env("ATUR_TEST_DIR", server.path())
                .env("HOME", server.path())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        })?;
        Ok(server)
    }

    /// A server that runs the computer's own Claude Code, as if not started
    /// from inside another one.
    fn real() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("atur-tools-")
            .tempdir_in("/tmp")?;
        let server = Self { directory };
        server.launch(|command| {
            for (name, _) in std::env::vars_os() {
                let text = name.to_string_lossy();
                if (text.starts_with("CLAUDE") && text != "CLAUDE_CONFIG_DIR")
                    || text.starts_with("ANTHROPIC")
                {
                    command.env_remove(&name);
                }
            }
        })?;
        Ok(server)
    }

    fn launch(&self, set: impl FnOnce(&mut Command)) -> Result {
        let mut command = Command::new(support::binary());
        command
            .args(["server", "start"])
            .env("ATUR_TERM_DIR", self.path())
            .env_remove("ATUR_TERM_SERVER_BIN");
        set(&mut command);
        let started = command.output()?;
        assert!(started.status.success(), "{started:?}");
        Ok(())
    }

    /// Starts a Claude thread with full access in `directory`.
    fn thread(
        &self,
        project: muxy_protocol::ProjectId,
        directory: ServerPath,
        model: Option<&str>,
        prompt: &str,
    ) -> Result<SessionId> {
        let started = self.client()?.start_thread(StartThread {
            project,
            operation: OperationId::new(),
            directory,
            agent: AgentProvider::Claude,
            model: model.map(str::to_owned),
            access: AgentAccess::Full,
            resume: None,
            prompt: Some(prompt.to_owned()),
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: None,
            plan: false,
        })?;
        Ok(started.id)
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn client(&self) -> Result<Client> {
        Ok(Client::connect(&self.path().join("server.sock"))?)
    }

    /// The MCP server in the command line of the agent of `thread`.
    fn tools(&self, thread: SessionId) -> Result<Value> {
        let id = format!("{:x}", thread.get());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            for file in std::fs::read_dir(self.path())? {
                let file = file?;
                if !file.file_name().to_string_lossy().starts_with("args.") {
                    continue;
                }
                let args = std::fs::read_to_string(file.path())?;
                let mut args = args.lines().skip_while(|arg| *arg != "--mcp-config");
                if let Some(config) = args.nth(1) {
                    let config: Value = serde_json::from_str(config)?;
                    let server = config["mcpServers"]["atur-terminal"].clone();
                    if server["env"]["ATUR_TERM_THREAD_ID"] == id.as_str() {
                        return Ok(server);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err("the agent got no tools".into())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::write(self.path().join("go"), "");
        if let Ok(client) = self.client() {
            let _ = client.stop_server();
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.path().join("server.sock").exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

struct Tools {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Tools {
    fn start(server: &Value) -> Result<Self> {
        let mut command = Command::new(server["command"].as_str().ok_or("command")?);
        for argument in server["args"].as_array().ok_or("args")? {
            command.arg(argument.as_str().ok_or("arg")?);
        }
        for (name, value) in server["env"].as_object().ok_or("env")? {
            command.env(name, value.as_str().ok_or("value")?);
        }
        let mut process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = process.stdin.take().ok_or("stdin")?;
        let output = BufReader::new(process.stdout.take().ok_or("stdout")?);
        Ok(Self {
            process,
            input,
            output,
        })
    }

    fn ask(&mut self, method: &str, params: &Value) -> Result<Value> {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        writeln!(self.input, "{request}")?;
        let mut line = String::new();
        self.output.read_line(&mut line)?;
        Ok(serde_json::from_str::<Value>(&line)?["result"].clone())
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Result<String> {
        let result = self.ask(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        )?;
        let text = result["content"][0]["text"].as_str().ok_or("text")?;
        if result["isError"] == true {
            return Err(text.to_owned().into());
        }
        Ok(text.to_owned())
    }
}

impl Drop for Tools {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn repository(at: &Path) -> Result<PathBuf> {
    std::fs::create_dir(at)?;
    for args in [
        vec!["init", "-q"],
        vec!["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(at)
            .status()?;
        assert!(status.success());
    }
    Ok(at.canonicalize()?)
}

fn records(client: &Client, thread: SessionId) -> Result<Vec<ThreadRecord>> {
    Ok(client.thread_history(thread, u64::MAX, 512)?.records)
}

fn reports(records: &[ThreadRecord]) -> usize {
    records
        .iter()
        .filter(|record| {
            matches!(&record.event, ThreadEvent::Prompt(prompt)
                if prompt.from.as_ref().is_some_and(|from| from.origin == PromptOrigin::Report))
        })
        .count()
}

#[test]
fn an_agent_delegates_waits_and_reads_through_a_real_server() -> Result {
    let server = Server::start()?;
    let client = server.client()?;
    let repository = repository(&server.path().join("repo"))?;
    let directory = ServerPath(repository.as_os_str().as_encoded_bytes().to_vec());
    let project = muxy_protocol::ProjectDescriptor::new(directory.clone(), []);
    let id = project.id;
    client.mutate_project(muxy_protocol::ProjectIntent {
        operation: OperationId::new(),
        mutation: muxy_protocol::ProjectMutation::Create(project),
    })?;
    let parent = server.thread(id, directory, None, "Work\nHOLD-IT")?;

    let mut tools = Tools::start(&server.tools(parent)?)?;
    let hello = tools.ask("initialize", &json!({ "protocolVersion": "2025-06-18" }))?;
    assert_eq!(hello["serverInfo"]["name"], "atur-terminal");
    assert!(
        tools
            .call("list_projects", &json!({}))?
            .contains("| repo |")
    );

    let started = tools.call(
        "delegate_task",
        &json!({ "prompt": "What is the answer?", "title": "Find the answer", "worktree": true }),
    )?;
    assert!(started.contains("branch atur-find-the-answer"), "{started}");
    let child = started
        .split_whitespace()
        .nth(2)
        .ok_or("child")?
        .trim_end_matches('.')
        .to_owned();
    let waited = tools.call(
        "wait_threads",
        &json!({ "threads": [child], "timeout_seconds": 20 }),
    )?;
    assert!(waited.contains("\"Find the answer\""), "{waited}");
    assert!(waited.contains("finished"), "{waited}");
    assert!(waited.contains("The answer is 42."), "{waited}");

    let listed = tools.call("list_threads", &json!({}))?;
    let parents = format!("child of {:016x}", parent.get());
    assert!(listed.contains(&parents), "{listed}");
    assert!(listed.contains("this thread"), "{listed}");
    let read = tools.call("read_thread", &json!({ "thread": child }))?;
    assert!(read.contains("What is the answer?"), "{read}");
    assert!(read.contains("agent:\nThe answer is 42."), "{read}");

    // The wait had the report, so the parent isn't prompted with it.
    std::fs::write(server.path().join("go"), "")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !records(&client, parent)?
        .iter()
        .any(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(reports(&records(&client, parent)?), 0);

    // Without a wait it is.
    tools.call(
        "send_to_thread",
        &json!({ "thread": child, "message": "Sure?" }),
    )?;
    while reports(&records(&client, parent)?) != 1 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    tools.call("rename_thread", &json!({ "title": "Answers" }))?;
    assert!(tools.call("list_threads", &json!({}))?.contains("Answers"));
    assert!(
        tools
            .call(
                "stop_child",
                &json!({ "thread": format!("{:x}", parent.get()) })
            )
            .is_err()
    );
    Ok(())
}

/// `cargo test -p muxy-cli --test agent_tools -- --ignored --nocapture`
#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn real_claude_delegates_and_hears_back() -> Result {
    let server = Server::real()?;
    let client = server.client()?;
    let folder = server.path().join("work");
    std::fs::create_dir(&folder)?;
    let directory = ServerPath(folder.canonicalize()?.into_os_string().into_encoded_bytes());
    let parent = server.thread(
        client.catalog()?.home,
        directory,
        Some("claude-haiku-5-5"),
        "Do exactly this. 1. List every tool you have whose name starts with mcp__atur-terminal__ in your reply. 2. Call delegate_task with the title \"Fruit\" and the prompt \"Reply with only the word PINEAPPLE.\" 3. End your turn at once without waiting. Later a report arrives: then reply with only the word it contains, in lower case.",
    )?;
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        let records = records(&client, parent)?;
        let turns = records
            .iter()
            .filter(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
            .count();
        if reports(&records) == 1 && turns == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "{records:#?}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut tools = Tools::start(&json!({
        "command": support::binary(),
        "args": ["mcp"],
        "env": {
            "ATUR_TERM_THREAD_ID": format!("{:x}", parent.get()),
            "ATUR_TERM_SOCKET": server.path().join("server.sock"),
        },
    }))?;
    let read = tools.call(
        "read_thread",
        &json!({ "thread": format!("{:x}", parent.get()) }),
    )?;
    writeln!(std::io::stdout(), "{read}")?;
    assert!(read.contains("delegate_task"));
    assert!(read.trim_end().ends_with("pineapple"), "{read}");
    Ok(())
}

/// Waits until `done` holds for the thread's records.
fn until(
    client: &Client,
    thread: SessionId,
    seconds: u64,
    done: impl Fn(&[ThreadRecord]) -> bool,
) -> Result<Vec<ThreadRecord>> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        let records = records(client, thread)?;
        if done(&records) {
            return Ok(records);
        }
        assert!(Instant::now() < deadline, "{records:#?}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn turns(records: &[ThreadRecord]) -> usize {
    records
        .iter()
        .filter(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
        .count()
}

fn report_texts(records: &[ThreadRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) if prompt.from.is_some() => Some(prompt.text.clone()),
            _ => None,
        })
        .collect()
}

fn real_thread(server: &Server, prompt: &str) -> Result<SessionId> {
    let folder = server.path().join("work");
    std::fs::create_dir(&folder)?;
    let directory = ServerPath(folder.canonicalize()?.into_os_string().into_encoded_bytes());
    let home = server.client()?.catalog()?.home;
    server.thread(home, directory, Some("claude-haiku-5-5"), prompt)
}

/// The user's Stop holds against a child's report until they say something.
#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn real_claude_stays_stopped_until_the_user_goes_on() -> Result {
    let server = Server::real()?;
    let client = server.client()?;
    let parent = real_thread(
        &server,
        "Do exactly this. 1. Call the MCP tool delegate_task with the title \"Fruit\" and the prompt \"Reply with only the word PINEAPPLE.\" 2. Then run the Bash command `sleep 90` in the foreground, with a timeout of 120000.",
    )?;
    until(&client, parent, 120, |records| {
        let delegated = records
            .iter()
            .position(|r| matches!(r.event, ThreadEvent::Delegated(_)));
        delegated.is_some_and(|at| {
            records[at..]
                .iter()
                .any(|r| matches!(&r.event, ThreadEvent::ToolStarted(tool) if tool.title.contains("sleep")))
        })
    })?;
    client.interrupt_thread(parent)?;
    until(&client, parent, 60, |records| {
        turns(records) == 1
            && records.iter().any(|record| {
                matches!(&record.event, ThreadEvent::Held(event) if event.held.is_some_and(
                    |held| held.reason == muxy_protocol::HeldReason::Stopped && held.waiting == 1
                ))
            })
    })?;
    std::thread::sleep(Duration::from_secs(10));
    let stopped = records(&client, parent)?;
    assert_eq!((turns(&stopped), reports(&stopped)), (1, 0));
    client.prompt_thread(parent, "Reply with only OK.".to_owned())?;
    let all = until(&client, parent, 120, |records| turns(records) == 3)?;
    let told = report_texts(&all);
    writeln!(std::io::stdout(), "{told:?}")?;
    assert!(told.len() == 1 && told[0].contains("PINEAPPLE"));
    Ok(())
}

/// A command left running doesn't hold the report for good, and the turn
/// after its end is reported on too.
#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn real_claude_reports_with_a_command_left_running() -> Result {
    let server = Server::real()?;
    let client = server.client()?;
    let parent = real_thread(
        &server,
        "Call the MCP tool delegate_task with the title \"Server\" and this prompt: \"Start the Bash command `sleep 110` with run_in_background and leave it running; the task needs it. Reply READY at once, without waiting for it. When it ends later, reply with only the word ENDED.\" Then end your turn. For each report that arrives, reply with only OK.",
    )?;
    let all = until(&client, parent, 180, |records| reports(records) == 1)?;
    let told = report_texts(&all);
    writeln!(std::io::stdout(), "{told:?}")?;
    assert!(
        told[0].contains("still runs in the background: "),
        "{told:?}"
    );
    let all = until(&client, parent, 180, |records| reports(records) == 2)?;
    let told = report_texts(&all);
    writeln!(std::io::stdout(), "{told:?}")?;
    assert!(
        told[1].contains("ENDED") && !told[1].contains("still runs"),
        "{told:?}"
    );
    Ok(())
}
