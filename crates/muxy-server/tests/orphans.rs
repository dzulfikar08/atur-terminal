//! A server that is killed can't stop its agents. The next one does, before
//! a thread's session is used again.

use std::error::Error;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use muxy_protocol::transport::connect;
use muxy_protocol::wire::{Decoder, Encoder};
use muxy_protocol::{
    AgentAccess, AgentProvider, AgentReply, AgentRequest, CONTROL, Message, OperationId, ReplyBody,
    RequestBody, RequestId, SUPPORTED, ServerPath, SessionId, StartThread, ThreadEvent,
    ThreadOpened,
};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// A server in a folder of its own, killed with it.
struct Server {
    directory: PathBuf,
    child: Child,
}

impl Server {
    fn start(directory: &Path, path: Option<&Path>) -> Result<Self> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_atur-term-server"));
        command
            .env("ATUR_TERM_DIR", directory)
            .env("ATUR_TERM_REMOTE_BIND", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(path) = path {
            let old = std::env::var("PATH").unwrap_or_default();
            command.env("PATH", format!("{}:{old}", path.display()));
        }
        Ok(Self {
            directory: directory.to_owned(),
            child: command.spawn()?,
        })
    }

    fn client(&self) -> Result<Client> {
        let socket = self.directory.join("server.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match connect(&socket) {
                Ok(stream) => break stream,
                Err(error) if Instant::now() > deadline => return Err(error.into()),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let (read, write) = stream.split()?;
        let mut decoder = Decoder::new(read);
        let (sender, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((_, message)) = decoder.next() {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut encoder = Encoder::new(write);
        let versions = SUPPORTED.to_vec();
        encoder.send(CONTROL, &Message::Hello { versions })?;
        Ok(Client {
            encoder,
            incoming,
            next: 0,
        })
    }

    /// SIGKILL: nothing of its own runs any more.
    fn kill(&mut self) -> Result {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Asked first, so it stops its agents.
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    encoder: Encoder<Box<dyn Write + Send>>,
    incoming: Receiver<Message>,
    next: u32,
}

impl Client {
    fn request(&mut self, body: RequestBody) -> Result<ReplyBody> {
        self.next += 1;
        let id = RequestId(self.next);
        self.encoder.send(CONTROL, &Message::Request { id, body })?;
        loop {
            if let Message::Reply { id: of, body } =
                self.incoming.recv_timeout(Duration::from_secs(20))?
                && of == id
            {
                return Ok(body);
            }
        }
    }

    fn agent(&mut self, request: AgentRequest) -> Result<AgentReply> {
        match self.request(RequestBody::Agent(request))? {
            ReplyBody::Agent(reply) => Ok(reply),
            other => Err(format!("{other:?}").into()),
        }
    }

    fn start(&mut self, directory: &Path, prompt: String) -> Result<SessionId> {
        let catalog = RequestBody::ReadCatalog {
            after: None,
            revision: None,
        };
        let ReplyBody::Catalog(page) = self.request(catalog)? else {
            return Err("no catalog".into());
        };
        let start = StartThread {
            project: page.home,
            operation: OperationId::new(),
            directory: ServerPath(directory.as_os_str().as_encoded_bytes().to_vec()),
            agent: AgentProvider::Claude,
            model: Some("haiku".to_owned()),
            access: AgentAccess::Full,
            resume: None,
            prompt: Some(prompt),
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: None,
            plan: false,
        };
        match self.agent(AgentRequest::Start(start))? {
            AgentReply::Started(info) => Ok(info.id),
            other => Err(format!("{other:?}").into()),
        }
    }

    fn open(&mut self, session: SessionId) -> Result<ThreadOpened> {
        let open = AgentRequest::Open {
            session,
            recent: 200,
            after: None,
        };
        match self.agent(open)? {
            AgentReply::Opened(opened) => Ok(*opened),
            other => Err(format!("{other:?}").into()),
        }
    }

    /// Opens the thread again until it is as wanted.
    fn until(
        &mut self,
        session: SessionId,
        what: &str,
        done: impl Fn(&ThreadOpened) -> bool,
    ) -> Result<ThreadOpened> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let opened = self.open(session)?;
            if done(&opened) {
                return Ok(opened);
            }
            if Instant::now() > deadline {
                return Err(format!("never happened: {what}: {opened:#?}").into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn finished(opened: &ThreadOpened) -> usize {
    let ends = |event: &ThreadEvent| matches!(event, ThreadEvent::TurnFinished(_));
    opened.records.iter().filter(|r| ends(&r.event)).count()
}

fn running(command: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", command])
        .output()
        .is_ok_and(|found| found.status.success())
}

/// Kills a server whose thread runs `command` in the background, and starts
/// the next one: opening the thread, or with `opened` off just the start, ends
/// the old agent with the command, and the session goes on.
fn a_killed_servers_agent_ends(name: &str, path: Option<&Path>, opened: bool) -> Result {
    let directory = std::env::temp_dir().join(format!("mxo-{name}-{}", std::process::id()));
    fs::create_dir_all(&directory)?;
    // Told from any other by its odd length.
    let command = format!("sleep 9{}{}", name.len(), std::process::id());
    let result = (|| -> Result {
        let mut first = Server::start(&directory, path)?;
        let mut client = first.client()?;
        let thread = client.start(
            &directory,
            format!(
                "Remember the word kiwi. Run `{command}` with the Bash tool and run_in_background true, then end your turn at once with the word STARTED."
            ),
        )?;
        client.until(thread, "the command runs", |opened| {
            finished(opened) == 1 && opened.info.background.count == 1
        })?;
        assert!(running(&command));
        first.kill()?;
        std::thread::sleep(Duration::from_millis(500));
        assert!(running(&command), "nothing to test: it ended by itself");

        let second = Server::start(&directory, path)?;
        let mut client = second.client()?;
        if !opened {
            // Nobody opens the thread: the start is enough.
            let deadline = Instant::now() + Duration::from_secs(10);
            while running(&command) {
                assert!(Instant::now() < deadline, "the command outlived its server");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // At once: the prompt waits until the old agent ended.
        client.agent(AgentRequest::Prompt {
            session: thread,
            text: "Which word did I ask you to remember? Just the word.".to_owned(),
            images: Vec::new(),
            steer: false,
        })?;
        let opened = client.until(thread, "the session goes on", |opened| {
            finished(opened) == 2
        })?;
        assert!(!running(&command), "the command outlived two servers");
        assert_eq!(opened.info.background.count, 0);
        let said = |what: &str| {
            opened.records.iter().any(|record| match &record.event {
                ThreadEvent::Text(text) => text.text.to_lowercase().contains(what),
                ThreadEvent::Warning(warning) => warning.text.contains(what),
                _ => false,
            })
        };
        assert!(said("kiwi"), "{opened:#?}");
        assert!(
            said("1 background task ended with the agent"),
            "{opened:#?}"
        );
        Ok(())
    })();
    let _ = Command::new("pkill").args(["-f", &command]).status();
    let _ = fs::remove_dir_all(&directory);
    result
}

/// Claude Code as far as this needs it: its background command is in a
/// process group of its own and ends only with a SIGTERM to the CLI.
const CLAUDE: &str = r#"#!/bin/sh
bye() { [ -z "$task" ] || kill -9 "$task"; exit 143; }
task=
trap bye TERM
say() { printf '{"type":"assistant","message":{"id":"m%s","content":[{"type":"text","text":"%s"}]}}\n' "$1" "$1"; }
while :; do
  read -r line || { sleep 0.1; [ -n "$task" ] || exit 0; continue; }
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"atur-1","response":{}}}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"abc-session"}'
      case "$line" in
        *run_in_background*)
          command=$(printf '%s' "$line" | sed 's/.*`\(sleep [0-9]*\)`.*/\1/')
          set -m; $command & task=$!; set +m
          echo '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash","description":"Sleep"}]}'
          say started ;;
        *) say kiwi ;;
      esac
      echo '{"type":"result","subtype":"success","usage":{}}' ;;
  esac
done
"#;

/// Runs `test` with a folder that holds [`CLAUDE`] as `claude`.
fn with_stand_in(name: &str, test: impl FnOnce(&Path) -> Result) -> Result {
    let bin = std::env::temp_dir().join(format!("mxo-bin-{name}-{}", std::process::id()));
    fs::create_dir_all(&bin)?;
    let program = bin.join("claude");
    fs::write(&program, CLAUDE)?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
    let result = test(&bin);
    let _ = fs::remove_dir_all(&bin);
    result
}

#[test]
fn the_next_server_ends_the_agent_of_a_killed_one() -> Result {
    with_stand_in("fake", |bin| {
        a_killed_servers_agent_ends("fake", Some(bin), true)
    })
}

#[test]
fn the_next_server_ends_the_agents_of_threads_nobody_opens() -> Result {
    with_stand_in("unopened", |bin| {
        a_killed_servers_agent_ends("unopened", Some(bin), false)
    })
}

/// A server on a copy of the data of one that runs, such as a restored
/// backup, leaves that one's agents alone.
#[test]
fn a_server_on_a_copy_leaves_the_others_agent_alone() -> Result {
    with_stand_in("copy", |bin| {
        let root = std::env::temp_dir().join(format!("mxo-copy-{}", std::process::id()));
        let (original, copy) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&original)?;
        fs::create_dir_all(&copy)?;
        let command = format!("sleep 97{}", std::process::id());
        let result = (|| -> Result {
            let first = Server::start(&original, Some(bin))?;
            let mut client = first.client()?;
            let prompt = format!("Run `{command}` with run_in_background true.");
            let thread = client.start(&original, prompt)?;
            let runs =
                |opened: &ThreadOpened| finished(opened) == 1 && opened.info.background.count == 1;
            client.until(thread, "the command runs", runs)?;
            let copied = Command::new("cp")
                .arg("-R")
                .args([original.join("sessions"), copy.join("sessions")])
                .status()?;
            assert!(copied.success());

            let second = Server::start(&copy, Some(bin))?;
            let mut other = second.client()?;
            let opened = other.open(thread)?;
            assert_eq!(opened.info.background.count, 0);
            // Longer than an agent gets to end.
            std::thread::sleep(Duration::from_secs(4));
            assert!(running(&command));
            assert!(runs(&client.open(thread)?));
            drop(second);
            assert!(running(&command));
            Ok(())
        })();
        let _ = Command::new("pkill").args(["-f", &command]).status();
        let _ = fs::remove_dir_all(&root);
        result
    })
}

#[test]
#[ignore = "starts the real Claude Code, which uses its account"]
fn the_next_server_ends_the_real_agent_of_a_killed_one() -> Result {
    a_killed_servers_agent_ends("real", None, true)
}
