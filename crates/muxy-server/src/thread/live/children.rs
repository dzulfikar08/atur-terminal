//! A thread's part in delegation: how it stands, the reports it owes its
//! parent, and the prompts other threads send it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use muxy_protocol::{
    AgentAccess, AgentState, ErrorCode, HeldReason, MAX_REPORT_TEXT, MAX_THREAD_RECORDS,
    PromptFrom, PromptOrigin, PromptSource, SessionId, ThreadEvent, ThreadFamily, ThreadOutcome,
    ThreadRecord, ThreadRef, ThreadReport, ThreadStatus, ToolKind, TurnOutcome,
};

use super::super::children::{Due, Task, attributed, cut, report_text};
use super::hold::{held, queued_from_threads};
use super::{Inner, Thread, WAKE, begin_stop, busy, interrupt_agent};
use crate::ServerError;

/// How far back a thread's last reply is looked for.
const REPLY_PAGES: usize = 8;

/// A report on its way to the parent, and whose it is.
#[derive(Clone, Debug)]
pub(crate) struct Reported {
    pub(crate) thread: ThreadRef,
    pub(crate) due: Due,
}

/// A prompt another thread sends.
pub(crate) struct FromThread {
    pub(crate) from: PromptFrom,
    /// The sender's [`rank`]: a thread that may do more takes nothing from
    /// it.
    pub(crate) rank: u8,
}

/// What a thread passes on to one it starts.
pub(crate) struct Caller {
    pub(crate) info: muxy_protocol::SessionInfo,
    pub(crate) provider: muxy_protocol::AgentProvider,
    pub(crate) settings: muxy_protocol::ThreadSettings,
    pub(crate) home: Option<super::super::discover::AgentHome>,
    pub(crate) depth: u8,
    pub(crate) title: String,
}

/// Whether a thread goes on by itself.
enum Standing {
    Working,
    /// It may still go on until then: its background work just ended, or it
    /// just left commands running.
    Soon(Duration),
    /// It waits for a person: the ID of what it asked, and what that is.
    Waiting(String, String),
    Settled,
    /// Its work is done but for commands it left running, such as a server:
    /// their titles.
    Left(String),
}

/// What a message that waits for the user counts as having asked.
const HELD: &str = "held";

/// `patience` is how long commands left running keep it from being done.
fn standing(inner: &Inner, patience: Duration) -> Standing {
    if inner.state == AgentState::Blocked {
        if let Some(approval) = inner.pending.first() {
            return Standing::Waiting(
                approval.id.clone(),
                format!("permission for {}", approval.title),
            );
        }
        if let Some(question) = inner.questions.first() {
            let texts: Vec<&str> = question.questions.iter().map(|q| q.text.as_str()).collect();
            return Standing::Waiting(question.id.clone(), texts.join("\n"));
        }
    }
    if busy(inner) {
        return Standing::Working;
    }
    if queued_from_threads(inner) > 0 && (inner.queue.paused || held(inner).is_some()) {
        return Standing::Waiting(
            HELD.to_owned(),
            "the user stopped this thread or has to let it go on; the message waits until then"
                .to_owned(),
        );
    }
    if !inner.queue.prompts.is_empty() && !inner.queue.paused {
        return Standing::Working;
    }
    let left = |since: std::time::Instant, all: Duration| {
        all.checked_sub(since.elapsed())
            .filter(|wait| !wait.is_zero())
    };
    let wakes = inner.news.and_then(|news| left(news, WAKE));
    let background = &inner.background;
    if background.count == 0 {
        return wakes.map_or(Standing::Settled, Standing::Soon);
    }
    // Not subagents or watches, which the agent goes on after.
    let commands = background.tasks.len() == background.count as usize
        && background
            .tasks
            .iter()
            .all(|task| task.kind == ToolKind::Command);
    if !commands {
        return Standing::Working;
    }
    if let Some(wait) = left(inner.quiet, patience).max(wakes) {
        return Standing::Soon(wait);
    }
    let titles: Vec<&str> = background.tasks.iter().map(|t| t.title.as_str()).collect();
    Standing::Left(titles.join(", "))
}

/// The agent starts a turn by itself, after its background work: one it
/// reported as left running is reported on once more.
pub(super) fn goes_on(inner: &mut Inner) {
    if let Some(task) = task(inner)
        && task.left
    {
        task.left = false;
        task.open = true;
    }
}

/// How much a thread may do, to compare two: plan mode changes nothing,
/// whatever the access.
pub(crate) fn rank(settings: &muxy_protocol::ThreadSettings) -> u8 {
    match settings.access {
        _ if settings.plan => 0,
        AgentAccess::Ask => 1,
        AgentAccess::AcceptEdits => 2,
        // Also what a newer build may add.
        _ => 3,
    }
}

/// The task the thread was delegated, if it was.
fn task(inner: &mut Inner) -> Option<&mut Task> {
    inner.meta.maker.as_mut()?.task.as_mut()
}

fn takes_reports(inner: &Inner) -> bool {
    !inner.discarded
        && !inner.unloaded
        && inner.meta.terminal.is_none()
        && !busy(inner)
        && inner.queue.prompts.is_empty()
        && held(inner).is_none()
}

fn not_its_child() -> ServerError {
    ServerError::new(
        ErrorCode::BadRequest,
        "That thread wasn't delegated by this one.",
    )
}

impl Thread {
    /// After every change of the thread: owes its parent a report when it
    /// ended or waits for a person, and asks for the reports due to it once
    /// it is idle.
    pub(super) fn follow_task(&self, inner: &mut Inner) {
        if inner.discarded || inner.unloaded {
            return;
        }
        if let Some(maker) = &inner.meta.maker
            && let Some(task) = &maker.task
            && (task.open || !task.due.is_empty())
        {
            let parent = maker.thread;
            if self.task_changed(inner) {
                self.save(inner);
                self.context.children.deliver(parent);
            }
        }
        self.context.index.note_busy(self.id, busy(inner));
        if (takes_reports(inner) && self.context.index.owes(self.id))
            || (!inner.turn && self.context.index.took(self.id))
        {
            self.context.children.deliver(self.id);
        }
        let records = self.show_hold(inner);
        if !records.is_empty() {
            self.publish(inner, &records);
        }
    }

    /// Updates the reports the thread owes; whether they changed.
    fn task_changed(&self, inner: &mut Inner) -> bool {
        let standing = standing(inner, self.context.children.patience());
        if let Standing::Waiting(id, what) = standing {
            let reply = last_turn(inner).map_or(String::new(), |turn| turn.reply);
            let Some(task) = task(inner) else {
                return false;
            };
            if !task.open || task.asked.as_ref() == Some(&id) {
                return false;
            }
            task.asked = Some(id);
            task.owe(ThreadReport {
                outcome: ThreadOutcome::Waiting,
                detail: cut(&what, MAX_REPORT_TEXT),
                reply,
            });
            return true;
        }
        let Some(task) = task(inner) else {
            return false;
        };
        // It was answered before the parent heard of it.
        let owed = task.due.len();
        task.due
            .retain(|due| due.report.outcome != ThreadOutcome::Waiting);
        let answered = task.due.len() != owed;
        if !task.open {
            return answered;
        }
        match standing {
            Standing::Soon(wait) => {
                self.context.children.look(self.id, wait);
                answered
            }
            Standing::Settled => {
                let report = self.report_of(inner);
                done(inner, report, false);
                true
            }
            Standing::Left(titles) => {
                let report = self.report_with(inner, &titles);
                done(inner, report, true);
                true
            }
            Standing::Working | Standing::Waiting(..) => answered,
        }
    }

    /// The time a report waited for may have passed.
    pub(in crate::thread) fn look_at_task(&self) {
        let mut inner = self.lock();
        self.follow_task(&mut inner);
    }

    /// How a thread that settled ended.
    fn report_of(&self, inner: &Inner) -> ThreadReport {
        let Some(turn) = last_turn(inner) else {
            return ThreadReport {
                outcome: ThreadOutcome::NotStarted,
                detail: String::new(),
                reply: String::new(),
            };
        };
        let (outcome, detail) = match turn.outcome {
            Some(TurnOutcome::Completed) => (ThreadOutcome::Finished, String::new()),
            Some(TurnOutcome::Failed(failed)) => {
                (ThreadOutcome::Failed, cut(&failed.reason, MAX_REPORT_TEXT))
            }
            // No agent ran since the thread was loaded: the previous server
            // left the turn open.
            _ if inner.generation == 0 || self.context.children.stopping() => (
                ThreadOutcome::Interrupted,
                "the server restarted. Send it a message to go on".to_owned(),
            ),
            _ if inner.meta.hold.reason == Some(HeldReason::Stopped) => (
                ThreadOutcome::Interrupted,
                "the user stopped it. It takes no messages until the user goes on with it"
                    .to_owned(),
            ),
            _ => (ThreadOutcome::Interrupted, String::new()),
        };
        ThreadReport {
            outcome,
            detail,
            reply: turn.reply,
        }
    }

    /// [`Thread::report_of`] one that left commands running.
    fn report_with(&self, inner: &Inner, titles: &str) -> ThreadReport {
        let mut report = self.report_of(inner);
        if !report.detail.is_empty() {
            report.detail.push_str(". ");
        }
        report.detail = cut(
            &format!("{}still runs in the background: {titles}", report.detail),
            MAX_REPORT_TEXT,
        );
        report
    }

    fn named(&self, inner: &Inner) -> ThreadRef {
        ThreadRef {
            session: self.id,
            title: super::convert::cut_to(inner.meta.title.clone(), muxy_protocol::MAX_LINK_TITLE),
        }
    }

    /// Up to `most` reports the parent hasn't got, on their way to it from
    /// here on: until they arrived or came back, nobody else gets them.
    pub(in crate::thread) fn send_reports(&self, most: usize) -> Vec<Reported> {
        let mut inner = self.peek();
        let thread = self.named(&inner);
        let due = task(&mut inner).map(|task| task.due.iter_mut());
        due.into_iter()
            .flatten()
            .filter(|due| due.waits())
            .take(most)
            .map(|due| {
                due.sending = true;
                Reported {
                    thread: thread.clone(),
                    due: due.clone(),
                }
            })
            .collect()
    }

    /// The parent didn't take the reports on their way to it.
    pub(in crate::thread) fn reports_back(&self) {
        if let Some(task) = task(&mut self.peek()) {
            for due in &mut task.due {
                due.sending = false;
            }
        }
    }

    /// When waits of the parent took reports: the numbers of its records.
    pub(in crate::thread) fn taken_at(&self) -> Vec<u64> {
        let mut inner = self.peek();
        let due = task(&mut inner).map(|task| task.due.iter());
        due.into_iter()
            .flatten()
            .filter_map(|due| due.taken)
            .collect()
    }

    /// Crosses off the reports a wait took in a turn that completed, and
    /// gives back those of one that didn't; `ended` says how the turn after
    /// each record ended, if it did.
    pub(in crate::thread) fn settle_taken(&self, ended: &HashMap<u64, bool>) {
        let mut inner = self.peek();
        let Some(task) = task(&mut inner) else {
            return;
        };
        let completed = |due: &Due| due.taken.and_then(|at| ended.get(&at)).copied();
        task.due.retain(|due| completed(due) != Some(true));
        for due in &mut task.due {
            if completed(due) == Some(false) {
                due.taken = None;
                due.again = true;
            }
        }
        self.save(&inner);
    }

    pub(crate) fn id(&self) -> SessionId {
        self.id
    }

    /// Whether this server runs an agent for the thread. One that is being
    /// started counts: the lock is held until it is noted.
    pub(crate) fn runs_agent(&self) -> bool {
        self.peek().agent.is_some()
    }

    /// The number of the thread's latest record.
    pub(crate) fn last_record(&self) -> u64 {
        self.peek().log.last_seq()
    }

    /// Whether the turn that ran at record `at` completed; `None` while it
    /// runs.
    pub(in crate::thread) fn completed_after(&self, at: u64) -> Option<bool> {
        let inner = self.peek();
        let mut from = at;
        loop {
            let (records, more) = inner.log.since(from, MAX_THREAD_RECORDS).ok()?;
            from = records.last()?.seq;
            let outcome = records.into_iter().find_map(|record| match record.event {
                ThreadEvent::TurnFinished(finished) => Some(finished.outcome),
                _ => None,
            });
            if let Some(outcome) = outcome {
                return Some(outcome == TurnOutcome::Completed);
            }
            if !more {
                return None;
            }
        }
    }

    /// The parent has those of `reports` that are this thread's.
    pub(in crate::thread) fn reports_taken(&self, reports: &[Reported]) {
        let mut inner = self.peek();
        let id = self.id;
        let Some(task) = task(&mut inner) else {
            return;
        };
        task.due.retain(|due| {
            !reports
                .iter()
                .any(|taken| taken.thread.session == id && taken.due.number == due.number)
        });
        self.save(&inner);
    }

    /// Whether the thread is idle, so reports can become its next prompt.
    pub(in crate::thread) fn takes_reports(&self) -> bool {
        takes_reports(&self.peek())
    }

    /// Whether a turn runs or is about to.
    pub(in crate::thread) fn is_busy(&self) -> bool {
        busy(&self.peek())
    }

    /// Whether a message of another thread would start a turn now.
    pub(crate) fn would_start(&self) -> bool {
        let inner = self.peek();
        !busy(&inner) && held(&inner).is_none()
    }

    /// Whether the thread's agent works, so that one of its tools can be
    /// waiting for an answer.
    pub(crate) fn works(&self) -> bool {
        let inner = self.peek();
        busy(&inner) || inner.background.count > 0
    }

    /// Makes `reports` the thread's next prompt, without those an earlier
    /// prompt already held. `false` when it is busy after all.
    pub(in crate::thread) fn take_reports(self: &Arc<Self>, reports: &[Reported]) -> bool {
        let mut inner = self.lock();
        if !takes_reports(&inner) {
            return false;
        }
        let held = held_reports(&inner);
        let new: Vec<&Reported> = reports
            .iter()
            .filter(|report| !held.contains(&(report.thread.session, report.due.number)))
            .collect();
        if new.is_empty() {
            return true;
        }
        let from = PromptFrom {
            origin: PromptOrigin::Report,
            threads: new
                .iter()
                .map(|report| PromptSource {
                    session: report.thread.session,
                    title: report.thread.title.clone(),
                    report: report.due.number,
                })
                .collect(),
        };
        let prompt = atur_agent::UserPrompt {
            text: report_text(&new),
            images: Vec::new(),
        };
        // A prompt the agent can't take is recorded as a failed turn, which
        // holds the report all the same.
        let (records, _) = self.start_prompt(&mut inner, prompt, Vec::new(), Some(from));
        self.publish(&mut inner, &records);
        true
    }

    /// How the thread stands, for `caller`. With `take`, what it has to
    /// say too; the reports among that are taken by the turn the caller runs
    /// at its record `at`.
    pub(crate) fn status(&self, caller: SessionId, take: bool, at: Option<u64>) -> ThreadStatus {
        let mut inner = self.lock();
        let standing = standing(&inner, self.context.children.patience());
        let mine = inner
            .meta
            .maker
            .as_ref()
            .is_some_and(|maker| maker.thread == caller);
        let mut reports: Vec<ThreadReport> = Vec::new();
        let due = task(&mut inner).filter(|_| mine);
        for due in due.into_iter().flat_map(|task| &mut task.due) {
            if due.waits() {
                reports.push(due.report.clone());
                if take {
                    due.taken = at;
                }
            }
        }
        if take && at.is_some() && !reports.is_empty() {
            self.save(&inner);
        }
        let settled =
            !reports.is_empty() || !matches!(standing, Standing::Working | Standing::Soon(_));
        if !take {
            // Asked again and again: reads no records.
            reports.clear();
        } else if reports.is_empty() {
            reports.extend(match standing {
                Standing::Working | Standing::Soon(_) => None,
                Standing::Waiting(_, what) => Some(ThreadReport {
                    outcome: ThreadOutcome::Waiting,
                    detail: cut(&what, MAX_REPORT_TEXT),
                    reply: last_turn(&inner).map_or(String::new(), |turn| turn.reply),
                }),
                Standing::Settled => Some(self.report_of(&inner)),
                Standing::Left(titles) => Some(self.report_with(&inner, &titles)),
            });
        }
        ThreadStatus {
            thread: self.named(&inner),
            state: inner.state,
            background: inner.background.count,
            settled,
            reports,
            above: false,
        }
    }

    /// Stops the child's turn for its parent, which hears no more of it;
    /// `cancel` also ends what its agent runs in the background. Refused
    /// while it works on something else than the parent's task. What the user
    /// queued runs next.
    pub(crate) fn stop_for(&self, caller: SessionId, cancel: bool) -> Result<(), ServerError> {
        let agent = {
            let mut inner = self.lock();
            if inner.discarded {
                return Err(ServerError::unknown_session(self.id));
            }
            if inner
                .meta
                .maker
                .as_ref()
                .is_none_or(|maker| maker.thread != caller)
            {
                return Err(not_its_child());
            }
            let works = busy(&inner) || inner.background.count > 0;
            let task = task(&mut inner).ok_or_else(not_its_child)?;
            if works && !task.own {
                return Err(ServerError::new(
                    ErrorCode::BadRequest,
                    "That thread works on something the user or another thread asked it since, so it was not stopped.",
                ));
            }
            // Only of the task that is stopped; earlier ones were done.
            if task.open {
                task.due
                    .retain(|due| due.report.outcome != ThreadOutcome::Waiting);
            }
            task.open = false;
            task.left = false;
            task.asked = None;
            self.save(&inner);
            let queued = inner.queue.prompts.len();
            inner.queue.prompts.retain(|queued| {
                queued
                    .from
                    .as_ref()
                    .is_none_or(|from| from.threads.iter().all(|t| t.session != caller))
            });
            if inner.queue.prompts.len() != queued {
                let records: Vec<ThreadRecord> =
                    self.queue_changed(&mut inner).into_iter().collect();
                self.publish(&mut inner, &records);
            }
            if !cancel {
                return interrupt_agent(&inner);
            }
            begin_stop(&mut inner)
        };
        // Waited for off the lock; the thread takes prompts again after.
        if let Some(agent) = agent {
            let clean = agent.stop_and_wait(super::STOP_WAIT) && agent.stopped_cleanly();
            self.agent_stopped(clean);
        }
        Ok(())
    }

    /// Sends another thread's prompt, unless this thread may do more than
    /// the sender.
    pub(crate) fn prompt_from(
        self: &Arc<Self>,
        text: &str,
        sender: FromThread,
        steer: bool,
    ) -> Result<(), ServerError> {
        self.prompt_as(text, Vec::new(), steer, Some(sender))
    }

    pub(super) fn check_sender(inner: &Inner, sender: &FromThread) -> Result<(), ServerError> {
        if rank(&inner.meta.settings()) > sender.rank {
            return Err(ServerError::new(
                ErrorCode::BadRequest,
                "That thread has more access than this one, so it takes no messages from it.",
            ));
        }
        Ok(())
    }

    /// The child's parent sent it a prompt, whose end it will report.
    pub(super) fn task_begins(&self, inner: &mut Inner, from: &PromptFrom, sent: bool) {
        let Some(maker) = &mut inner.meta.maker else {
            return;
        };
        let parents = from.threads.iter().any(|t| t.session == maker.thread);
        // A message that wasn't sent failed its sender's call already; a
        // task's start did not.
        if parents
            && (sent || from.origin == PromptOrigin::Task)
            && let Some(task) = &mut maker.task
        {
            task.open = true;
            task.left = false;
            self.save(inner);
        }
    }

    /// Records that the thread delegated to `child`.
    pub(crate) fn delegated(&self, child: ThreadRef) {
        let mut inner = self.lock();
        let records: Vec<ThreadRecord> = self
            .append(&mut inner, ThreadEvent::Delegated(child))
            .into_iter()
            .collect();
        self.publish(&mut inner, &records);
    }

    /// What the thread passes on to one it starts.
    pub(crate) fn caller(&self) -> Caller {
        let inner = self.peek();
        let meta = &inner.meta;
        Caller {
            info: meta.info.clone(),
            provider: meta.provider,
            settings: meta.settings(),
            home: meta.home.clone(),
            depth: meta.maker.as_ref().map_or(0, |maker| maker.depth),
            title: self.named(&inner).title,
        }
    }

    /// The threads around this one, for an app that opens it.
    pub(super) fn family(&self, inner: &Inner) -> Option<ThreadFamily> {
        let parent = inner
            .meta
            .maker
            .as_ref()
            .filter(|maker| maker.task.is_some())
            .map(|maker| maker.thread);
        let children: Vec<SessionId> = self
            .context
            .index
            .made_by(self.id)
            .into_iter()
            .filter(|(_, made)| made.child)
            .map(|(id, _)| id)
            .collect();
        if parent.is_none() && children.is_empty() {
            return None;
        }
        let mut family = ThreadFamily::default();
        // Only threads that still exist.
        for (info, thread) in self.context.catalog.threads() {
            let named = || ThreadRef {
                session: info.id,
                title: super::convert::cut_to(thread.title.clone(), muxy_protocol::MAX_LINK_TITLE),
            };
            if Some(info.id) == parent {
                family.parent = Some(named());
            } else if children.contains(&info.id)
                && family.children.len() < muxy_protocol::MAX_LISTED_THREADS
            {
                family.children.push(named());
            }
        }
        Some(family)
    }
}

/// The task ended: its report is due.
fn done(inner: &mut Inner, report: ThreadReport, left: bool) {
    if let Some(task) = task(inner) {
        task.open = false;
        task.left = left;
        task.asked = None;
        task.owe(report);
    }
}

/// `prompt` as the agent gets it.
pub(super) fn given(
    prompt: &atur_agent::UserPrompt,
    from: Option<&PromptFrom>,
) -> atur_agent::UserPrompt {
    let mut prompt = prompt.clone();
    if let Some(from) = from {
        prompt.text = attributed(&prompt.text, from);
    }
    prompt
}

/// The reports the thread's latest prompts held. One that isn't crossed off
/// yet can only be among them: it was sent just before the server died.
fn held_reports(inner: &Inner) -> Vec<(SessionId, u32)> {
    let Ok(page) = inner.log.before(u64::MAX, MAX_THREAD_RECORDS) else {
        return Vec::new();
    };
    page.records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Prompt(prompt) => prompt.from.as_ref(),
            _ => None,
        })
        .flat_map(|from| &from.threads)
        .filter(|source| source.report > 0)
        .map(|source| (source.session, source.report))
        .collect()
}

/// The end of a thread's latest turn.
struct LastTurn {
    /// `None` while it runs.
    outcome: Option<TurnOutcome>,
    /// The agent's last message in it, cut to what a report holds.
    reply: String,
}

/// Reads the latest turn from its end: the outcome, then the last message
/// before it. `None` for a thread that never ran one.
fn last_turn(inner: &Inner) -> Option<LastTurn> {
    let mut outcome = None;
    // The message's item, and its parts, newest first.
    let mut item: Option<String> = None;
    let mut parts: Vec<String> = Vec::new();
    let mut before = u64::MAX;
    let mut found = false;
    'pages: for _ in 0..REPLY_PAGES {
        let Ok(page) = inner.log.before(before, MAX_THREAD_RECORDS) else {
            break;
        };
        for record in page.records.into_iter().rev() {
            before = record.seq;
            match record.event {
                ThreadEvent::TurnFinished(_) if found => break 'pages,
                ThreadEvent::TurnFinished(finished) => {
                    found = true;
                    outcome = Some(finished.outcome);
                }
                ThreadEvent::Prompt(prompt) if !prompt.steer => {
                    found = true;
                    break 'pages;
                }
                // The whole message, which replaces its parts.
                ThreadEvent::Text(text) if item.is_none() => {
                    parts.push(text.text);
                    break 'pages;
                }
                ThreadEvent::TextDelta(text)
                    if item.as_ref().is_none_or(|item| *item == text.item) =>
                {
                    item = Some(text.item);
                    parts.push(text.text);
                }
                ThreadEvent::TextDelta(_) | ThreadEvent::Text(_) => break 'pages,
                _ => {}
            }
        }
        if !page.more_before {
            break;
        }
    }
    parts.reverse();
    (found || !parts.is_empty()).then(|| LastTurn {
        outcome,
        reply: cut(parts.concat().trim(), MAX_REPORT_TEXT),
    })
}
