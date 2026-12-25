//! Runs an agent process and connects it to its adapter.
//!
//! Four threads serve one agent: a writer that owns its input, a reader that
//! feeds its output to the adapter, one that drains its stderr, and a watcher
//! that waits for it to exit. The caller never blocks on the agent.
//!
//! The agent runs in a process group of its own. When it exits, the watcher
//! kills the group (the commands and servers the agent started) while the
//! agent is still unreaped, so the group ID cannot have been reused, and only
//! then reaps it. `stop` kills the group under the same lock and only while
//! the agent is unreaped, for the same reason. Commands that leave the group
//! on purpose (`setsid`) are out of reach; if one keeps the agent's output
//! open, the watcher ends the run after a grace period instead of the reader.
//! Claude Code gives each background command a group of its own, so only the
//! CLI itself can end those: `stop` asks it to with SIGTERM and kills the
//! group only when that takes too long.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process, kill_process_group, waitid,
};
use serde_json::Value;

use crate::{
    Adapter, AgentSpec, ApprovalId, Decision, QuestionAnswer, QuestionId, Step, ThreadEvent,
    adapter_for,
};

/// How long an agent gets to exit after SIGTERM before its process group is
/// killed. Claude Code takes 0.1 s, and 1.6 s with a background command that
/// ignores the signal.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long the output may stay open after the agent exited.
const GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);

struct Shared {
    adapter: Box<dyn Adapter>,
    /// Messages for the writer thread; `None` once the input is closed. The
    /// queue is unbounded: an agent that stops reading holds its messages
    /// until it is stopped.
    writer: Option<Sender<Value>>,
    events: Sender<ThreadEvent>,
    /// The agent exited; the adapter takes no more input.
    closed: bool,
}

impl Shared {
    /// Queues the step's messages for the agent and hands its events to the
    /// receiver. Never blocks.
    fn apply(&mut self, step: Step) -> io::Result<()> {
        let mut result = Ok(());
        for message in step.send {
            let sent = self
                .writer
                .as_ref()
                .is_some_and(|w| w.send(message).is_ok());
            if !sent {
                result = Err(broken_pipe());
            }
        }
        for event in step.events {
            // A receiver that went away no longer wants events.
            let _ = self.events.send(event);
        }
        result
    }
}

fn broken_pipe() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the agent has stopped")
}

/// How far stopping the agent went.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stopping {
    No,
    Asked,
    Killed,
}

/// The agent's process, and whether it was reaped (its PID released).
struct Proc {
    child: Child,
    group: Option<Pid>,
    reaped: bool,
    stopping: Stopping,
    /// It exited by itself after it was asked to.
    clean: bool,
}

impl Proc {
    /// Kills the agent and its group, unless the PID was already released.
    fn kill(&mut self) {
        if !self.reaped {
            self.stopping = Stopping::Killed;
            kill_group(self.group);
            let _ = self.child.kill();
        }
    }

    /// Asks the agent to exit, unless the PID was already released.
    fn terminate(&mut self) {
        if !self.reaped
            && let Some(pid) = self.group
        {
            // One that exited just before did so by itself.
            let exited = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
            );
            if matches!(exited, Ok(None)) {
                self.stopping = Stopping::Asked;
            }
            let _ = kill_process(pid, Signal::TERM);
        }
    }

    fn exited(&mut self, status: Option<std::process::ExitStatus>) -> Option<i32> {
        let code = status.and_then(|status| status.code());
        self.reaped = true;
        self.clean = self.stopping == Stopping::Asked && code.is_some();
        code
    }
}

/// One running agent process.
///
/// Events arrive on the receiver returned by [`AgentRun::start`]. The last
/// event is [`ThreadEvent::Exited`]; before it, the adapter ends the running
/// turn and the queued prompts if the agent died in the middle of them.
pub struct AgentRun {
    shared: Arc<Mutex<Shared>>,
    proc: Arc<Mutex<Proc>>,
    stopped: AtomicBool,
}

impl std::fmt::Debug for AgentRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRun").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Pipes {
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
}

impl AgentRun {
    pub fn start(spec: &AgentSpec) -> io::Result<(Self, Receiver<ThreadEvent>)> {
        spec.check_arguments()?;
        let mut command = Command::new(&spec.program);
        for name in &spec.env_remove {
            command.env_remove(name);
        }
        let mut child = command
            .args(spec.command_args())
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let group = Pid::from_raw(i32::try_from(child.id()).unwrap_or(0));
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (events, receiver) = channel();
        let run = Self {
            shared: Arc::new(Mutex::new(Shared {
                adapter: adapter_for(spec),
                writer: None,
                events,
                closed: false,
            })),
            proc: Arc::new(Mutex::new(Proc {
                child,
                group,
                reaped: false,
                stopping: Stopping::No,
                clean: false,
            })),
            stopped: AtomicBool::new(false),
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err(io::Error::other("the agent's pipes are missing"));
        };
        // On failure `run` is dropped, which stops the agent.
        run.wire(
            spec,
            Pipes {
                stdin,
                stdout,
                stderr,
            },
        )?;
        Ok((run, receiver))
    }

    fn wire(&self, spec: &AgentSpec, pipes: Pipes) -> io::Result<()> {
        let Pipes {
            stdin,
            stdout,
            stderr,
        } = pipes;
        let name = |role: &str| format!("{}-{role}", spec.program);

        let (writer, queue) = channel();
        thread::Builder::new()
            .name(name("input"))
            .spawn(move || write_agent(stdin, &queue))?;
        lock(&self.shared).writer = Some(writer);

        // Agents print diagnostics, sometimes with prompt text, on stderr. It
        // is drained so the agent never blocks on it, and logged at debug.
        let program = spec.program.clone();
        thread::Builder::new().name(name("stderr")).spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::debug!("{program}: {line}");
            }
        })?;

        let (exit, exit_code) = channel();
        let proc = Arc::clone(&self.proc);
        let watched = Arc::clone(&self.shared);
        thread::Builder::new()
            .name(name("exit"))
            .spawn(move || watch_exit(&proc, &watched, &exit))?;

        {
            let mut guard = lock(&self.shared);
            let step = guard.adapter.start();
            guard.apply(step)?;
        }

        let shared = Arc::clone(&self.shared);
        thread::Builder::new()
            .name(name("output"))
            .spawn(move || read_agent(stdout, &shared, &exit_code))?;
        Ok(())
    }

    fn act(&self, act: impl FnOnce(&mut dyn Adapter) -> Step) -> io::Result<()> {
        let mut guard = lock(&self.shared);
        if guard.closed {
            return Err(broken_pipe());
        }
        let step = act(guard.adapter.as_mut());
        guard.apply(step)
    }

    pub fn prompt(&self, text: &str) -> io::Result<()> {
        self.act(|adapter| adapter.prompt(text))
    }

    /// Steers the running turn ([`Adapter::steer`]).
    pub fn steer(&self, prompt: crate::UserPrompt) -> io::Result<()> {
        self.act(|adapter| adapter.steer(prompt))
    }

    /// Sends a prompt with its images.
    pub fn submit(&self, prompt: crate::UserPrompt) -> io::Result<()> {
        self.act(|adapter| adapter.submit(prompt))
    }

    pub fn interrupt(&self) -> io::Result<()> {
        self.act(|adapter| adapter.interrupt())
    }

    pub fn answer(&self, approval: &ApprovalId, decision: Decision) -> io::Result<()> {
        self.act(|adapter| adapter.answer(approval, decision))
    }

    /// Changes the running agent's settings ([`Adapter::configure`]); whether
    /// it took all of them.
    pub fn configure(&self, spec: &AgentSpec) -> io::Result<bool> {
        let mut all = false;
        self.act(|adapter| {
            let (step, took) = adapter.configure(spec);
            all = took;
            step
        })?;
        Ok(all)
    }

    /// Lowers the running agent's access at once ([`Adapter::restrict`]).
    pub fn restrict(&self, spec: &AgentSpec) -> io::Result<()> {
        self.act(|adapter| adapter.restrict(spec))
    }

    /// Answers a question the agent asked, or declines it with `None`.
    pub fn answer_question(
        &self,
        question: &QuestionId,
        answers: Option<Vec<QuestionAnswer>>,
    ) -> io::Result<()> {
        self.act(|adapter| adapter.answer_question(question, answers))
    }

    /// Closes the agent's input and asks it to exit with SIGTERM, on which it
    /// ends what it runs in the background, and kills its process group if it
    /// still runs after a short grace period. Returns at once;
    /// [`ThreadEvent::Exited`] reports the end.
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        lock(&self.shared).writer = None;
        lock(&self.proc).terminate();
        let proc = Arc::clone(&self.proc);
        let reaper = thread::Builder::new()
            .name("agent-stop".to_owned())
            .spawn(move || {
                let deadline = Instant::now() + STOP_GRACE;
                while Instant::now() < deadline && !lock(&proc).reaped {
                    thread::sleep(POLL);
                }
                lock(&proc).kill();
            });
        if reaper.is_err() {
            lock(&self.proc).kill();
        }
    }

    /// Stops the agent and waits until its process has ended, at most
    /// `timeout`; returns whether it ended. For handing its session to
    /// another process, which must not write to it at the same time.
    pub fn stop_and_wait(&self, timeout: Duration) -> bool {
        self.stop();
        let deadline = Instant::now() + timeout;
        loop {
            if lock(&self.proc).reaped {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL);
        }
    }
}

impl AgentRun {
    /// Calls `look` with the agent's PID, which is its own until this
    /// returns; `None` when it ended.
    pub fn with_pid<T>(&self, look: impl FnOnce(u32) -> T) -> Option<T> {
        let proc = lock(&self.proc);
        (!proc.reaped).then(|| look(proc.child.id()))
    }

    /// Whether the agent exited by itself after [`Self::stop`]. Otherwise,
    /// killed or crashed, what it ran in the background may go on.
    pub fn stopped_cleanly(&self) -> bool {
        lock(&self.proc).clean
    }
}

impl Drop for AgentRun {
    fn drop(&mut self) {
        self.stop();
    }
}

fn kill_group(group: Option<Pid>) {
    if let Some(group) = group {
        // Fails with "no such process" once everything in it ended.
        let _ = kill_process_group(group, Signal::KILL);
    }
}

/// Waits for the agent to exit without reaping it, kills what it left in its
/// group, then reaps it. If the output is still open after the grace period
/// (a detached grandchild holds it), the thread is ended from here.
fn watch_exit(proc: &Mutex<Proc>, shared: &Mutex<Shared>, exit: &Sender<Option<i32>>) {
    let pid = lock(proc).group;
    let exited_unreaped = pid.is_some_and(|pid| {
        loop {
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Ok(_) => break true,
                Err(Errno::INTR) => {}
                Err(error) => {
                    log::debug!("waitid on the agent failed ({error}); polling instead");
                    break false;
                }
            }
        }
    });
    let code = if exited_unreaped {
        let mut guard = lock(proc);
        kill_group(guard.group);
        let status = guard.child.wait().ok();
        guard.exited(status)
    } else {
        // Without `waitid` the group can't be killed safely after the exit:
        // poll, holding the lock only briefly so `stop` can still kill.
        loop {
            let mut guard = lock(proc);
            match guard.child.try_wait() {
                Ok(None) => {}
                result => {
                    break guard.exited(result.ok().flatten());
                }
            }
            drop(guard);
            thread::sleep(POLL);
        }
    };
    let _ = exit.send(code);
    thread::sleep(GRACE);
    finish(shared, code);
}

/// Ends the run once: the adapter closes the open turn and queue, then
/// `Exited` goes out last.
fn finish(shared: &Mutex<Shared>, code: Option<i32>) {
    let mut guard = lock(shared);
    if guard.closed {
        return;
    }
    guard.closed = true;
    let step = guard.adapter.closed();
    guard.writer = None;
    let _ = guard.apply(step);
    let _ = guard.events.send(ThreadEvent::Exited { code });
}

fn write_agent(mut stdin: ChildStdin, queue: &Receiver<Value>) {
    for message in queue {
        let mut line = message.to_string();
        line.push('\n');
        if let Err(error) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
        {
            log::debug!("could not write to the agent: {error}");
            return;
        }
    }
    // The queue closed: dropping stdin tells the agent there is no more input.
}

fn read_agent(stdout: ChildStdout, shared: &Mutex<Shared>, exit_code: &Receiver<Option<i32>>) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                log::debug!("agent printed a line that is not JSON ({error})");
                continue;
            }
        };
        let mut guard = lock(shared);
        if guard.closed {
            // The watcher already ended the run; nothing may follow `Exited`.
            return;
        }
        let step = guard.adapter.receive(message);
        if let Err(error) = guard.apply(step) {
            log::debug!("agent reply not sent: {error}");
        }
    }
    // The output ends when the agent and its group are gone; the watcher
    // has the exit code by then or very soon.
    let code = exit_code.recv().ok().flatten();
    finish(shared, code);
}
