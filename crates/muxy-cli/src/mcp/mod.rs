//! Atur's tools for the agent of a thread, over the Model Context Protocol
//! on standard input and output. The server starts an agent with this as one
//! of its MCP servers and names the thread in the environment, so an agent
//! can't act as another thread.
//!
//! A tool is one entry of a group; [`GROUPS`] lists the groups.

mod pull_requests;
mod threads;
mod transcript;

use std::collections::HashMap;
use std::error::Error;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use muxy_client::{Client, ClientError};
use muxy_protocol::{
    AGENT_TOOLS_SERVER, AGENT_TOOLS_SOCKET_VARIABLE, AGENT_TOOLS_THREAD_VARIABLE, ClientKind,
    SessionId,
};
use serde_json::{Value, json};

/// Every tool, by group. Agents pay for each description in every thread:
/// keep them short.
const GROUPS: [&[Tool]; 2] = [threads::TOOLS, pull_requests::TOOLS];
/// The protocol versions this speaks, the newest first; they don't differ in
/// what is used here.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) description: &'static str,
    /// The JSON schema of each parameter, and which are required.
    pub(super) parameters: fn() -> (Value, &'static [&'static str]),
    /// Changes nothing.
    pub(super) reads: bool,
    /// Changes something outside the thread that can't simply be taken
    /// back, such as GitHub.
    pub(super) destructive: bool,
    pub(super) run: fn(&Call<'_>) -> Result<String, String>,
}

/// One use of a tool.
pub(super) struct Call<'a> {
    pub(super) caller: &'a Caller,
    pub(super) arguments: &'a Value,
    cancelled: &'a AtomicBool,
}

impl Call<'_> {
    /// Whether the agent no longer waits for the answer.
    pub(super) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn text(&self, name: &str) -> Result<Option<&str>, String> {
        match self.arguments.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(format!("{name} must be a string")),
        }
    }

    pub(super) fn required(&self, name: &str) -> Result<&str, String> {
        self.text(name)?
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| format!("{name} is missing"))
    }

    pub(super) fn flag(&self, name: &str) -> Result<bool, String> {
        match self.arguments.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(format!("{name} must be true or false")),
        }
    }

    pub(super) fn number(&self, name: &str) -> Result<Option<u64>, String> {
        match self.arguments.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{name} must be a whole number")),
        }
    }
}

/// The thread the tools act for, and its connection to the server.
pub(super) struct Caller {
    pub(super) thread: SessionId,
    socket: PathBuf,
    client: Mutex<Option<Client>>,
}

impl Caller {
    fn from_environment() -> Result<Self, String> {
        let variable = |name: &str| {
            std::env::var(name)
                .map_err(|_| format!("{name} is not set: Atur Terminal's server starts this for its threads; it does not run by hand"))
        };
        let thread = variable(AGENT_TOOLS_THREAD_VARIABLE)?;
        Ok(Self {
            thread: threads::thread_id(&thread)?,
            socket: variable(AGENT_TOOLS_SOCKET_VARIABLE)?.into(),
            client: Mutex::default(),
        })
    }

    /// Asks the server, connecting first when there is no connection or the
    /// last one was lost.
    pub(super) fn ask<T>(
        &self,
        ask: impl FnOnce(&Client) -> Result<T, ClientError>,
    ) -> Result<T, String> {
        let client = {
            let mut client = lock(&self.client);
            if let Some(client) = client.as_ref() {
                client.clone()
            } else {
                let new = Client::connect(&self.socket)
                    .and_then(|new| new.identify(ClientKind::Cli).map(|_| new))
                    .map_err(|error| format!("Atur's server can't be reached: {error}"))?;
                client.insert(new).clone()
            }
        };
        ask(&client).map_err(|error| {
            if matches!(error, ClientError::Disconnected | ClientError::Io(_)) {
                *lock(&self.client) = None;
            }
            error.to_string()
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn run() -> Result<(), Box<dyn Error>> {
    let caller = Arc::new(Caller::from_environment()?);
    serve(
        io::stdin().lock(),
        &Arc::new(Mutex::new(io::stdout())),
        &caller,
    )?;
    Ok(())
}

/// The calls that run, by the ID of their request.
type Running = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

/// Answers until the input ends, and the process with it. Each tool call has a thread of its own, so
/// a wait holds up nothing else.
fn serve<W: Write + Send + 'static>(
    input: impl BufRead,
    output: &Arc<Mutex<W>>,
    caller: &Arc<Caller>,
) -> io::Result<()> {
    let running = Running::default();
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            send(output, &failure(&Value::Null, -32700, "not JSON"))?;
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let parameters = &message["params"];
        let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
            if method == "notifications/cancelled"
                && let Some(call) = lock(&running).get(&parameters["requestId"].to_string())
            {
                call.store(true, Ordering::Release);
            }
            continue;
        };
        match method {
            "tools/call" => call_tool(id.clone(), parameters, output, caller, &running)?,
            // An answer to something this never asked.
            "" => {}
            _ => send(output, &answer(id, method, parameters))?,
        }
    }
    Ok(())
}

fn answer(id: &Value, method: &str, parameters: &Value) -> Value {
    let result = match method {
        "initialize" => {
            let asked = parameters["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS
                .into_iter()
                .find(|version| *version == asked)
                .unwrap_or(VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": AGENT_TOOLS_SERVER,
                    "version": env!("CARGO_PKG_VERSION"),
                },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools().map(describe).collect::<Vec<_>>() }),
        _ => return failure(id, -32601, "no such method"),
    };
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn tools() -> impl Iterator<Item = &'static Tool> {
    GROUPS.into_iter().flatten()
}

fn describe(tool: &Tool) -> Value {
    let (properties, required) = (tool.parameters)();
    json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        },
        // Only what differs from MCP's defaults (not read-only, destructive).
        "annotations": if tool.reads {
            json!({ "readOnlyHint": true })
        } else {
            json!({ "destructiveHint": tool.destructive })
        },
    })
}

fn call_tool<W: Write + Send + 'static>(
    id: Value,
    parameters: &Value,
    output: &Arc<Mutex<W>>,
    caller: &Arc<Caller>,
    running: &Running,
) -> io::Result<()> {
    let name = parameters["name"].as_str().unwrap_or_default();
    let Some(tool) = tools().find(|tool| tool.name == name) else {
        return send(output, &failure(&id, -32602, "no such tool"));
    };
    let arguments = parameters["arguments"].clone();
    let key = id.to_string();
    let cancelled = Arc::new(AtomicBool::new(false));
    lock(running).insert(key.clone(), Arc::clone(&cancelled));
    let (output, caller, running) = (Arc::clone(output), Arc::clone(caller), Arc::clone(running));
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let result = (tool.run)(&Call {
                caller: &caller,
                arguments: &arguments,
                cancelled: &cancelled,
            });
            lock(&running).remove(&key);
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let (text, failed) = match result {
                Ok(text) => (text, false),
                Err(text) => (text, true),
            };
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": failed,
                },
            });
            // The agent went away.
            let _ = send(&output, &reply);
        })?;
    Ok(())
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn send<W: Write>(output: &Mutex<W>, message: &Value) -> io::Result<()> {
    let mut output = lock(output);
    writeln!(output, "{message}")?;
    output.flush()
}

/// How often a wait looks at the threads again.
pub(super) const POLL: Duration = Duration::from_millis(400);

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    fn exchange(lines: &[Value]) -> Vec<Value> {
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        let input = lines.join("\n");
        let output = Arc::new(Mutex::new(Vec::new()));
        let caller = Arc::new(Caller {
            thread: SessionId::new(1).unwrap(),
            socket: "/nonexistent/atur.sock".into(),
            client: Mutex::default(),
        });
        serve(input.as_bytes(), &output, &caller).unwrap();
        while Arc::strong_count(&output) > 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let text = String::from_utf8(lock(&output).clone()).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn the_handshake_lists_the_tools_and_a_failed_call_is_the_agents_to_read() {
        let answers = exchange(&[
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":"a","method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":2,"method":"resources/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_threads","arguments":{}}}),
        ]);
        assert_eq!(answers.len(), 4);
        assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
        let listed = answers[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(answers[1]["id"], "a");
        assert!(listed.iter().any(|tool| tool["name"] == "delegate_task"));
        assert_eq!(answers[2]["error"]["code"], -32601);
        assert_eq!(answers[3]["result"]["isError"], true);
    }

    /// Agents run these without asking, so none may do more than read or
    /// change the thread itself: its title, and which pull requests it
    /// links and watches. Merging, pushing, commenting and rerunning ask.
    #[test]
    fn the_tools_that_need_no_approval_change_no_other_thread() {
        const OWN: [&str; 3] = ["rename_thread", "pull_request_link", "pull_request_watch"];
        for name in muxy_protocol::AGENT_TOOLS_ALLOWED {
            let tool = tools().find(|tool| tool.name == name);
            assert!(
                tool.is_some_and(|tool| tool.reads || OWN.contains(&tool.name)),
                "{name}"
            );
        }
        let reading = tools().filter(|tool| tool.reads).count();
        assert_eq!(
            reading + OWN.len(),
            muxy_protocol::AGENT_TOOLS_ALLOWED.len()
        );
        for name in [
            "pull_request_merge",
            "pull_request_create",
            "ci_rerun",
            "pull_request_comment",
            "pull_request_update",
        ] {
            assert!(
                !muxy_protocol::AGENT_TOOLS_ALLOWED.contains(&name),
                "{name}"
            );
        }
    }

    /// What every thread pays for the tools, in characters.
    #[test]
    fn the_descriptions_stay_small() {
        let size: usize = tools().map(|tool| describe(tool).to_string().len()).sum();
        // About 4 KB for threads, 3 KB for pull requests.
        assert!(size < 7600, "{size}");
    }
}
