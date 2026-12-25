//! What other threads send waits for the user: after the user stopped the
//! thread, after too many turns of other threads' prompts in a row, and
//! after a server that died. The user's next prompt, or going on, lets it in.

use std::sync::Arc;

use muxy_protocol::{
    ErrorCode, Held, HeldEvent, HeldReason, MAX_TURNS_FROM_REPORTS, MAX_TURNS_FROM_THREADS,
    PromptFrom, PromptOrigin, TextEvent, ThreadEvent, ThreadRecord,
};

use super::{Inner, Thread, handed};
use crate::ServerError;

/// Why the thread takes nothing from other threads now, if it doesn't.
pub(super) fn held(inner: &Inner) -> Option<HeldReason> {
    let hold = &inner.meta.hold;
    let many = hold.turns >= MAX_TURNS_FROM_THREADS || hold.reports >= MAX_TURNS_FROM_REPORTS;
    hold.reason.or_else(|| many.then_some(HeldReason::Turns))
}

/// Holds what other threads send until the user goes on.
pub(super) fn hold(inner: &mut Inner, reason: HeldReason) {
    // What the user did says more than what happened to the server.
    if inner.meta.hold.reason != Some(HeldReason::Stopped) {
        inner.meta.hold.reason = Some(reason);
    }
}

/// The user goes on.
pub(super) fn release(inner: &mut Inner) {
    inner.meta.hold.reason = None;
    inner.meta.hold.turns = 0;
    inner.meta.hold.reports = 0;
}

/// The user goes on; only what they queued themselves stays stopped past a
/// steer.
pub(super) fn release_queue(inner: &mut Inner) {
    release(inner);
    if queued_from_threads(inner) == inner.queue.prompts.len() {
        inner.queue.paused = false;
    }
}

/// Where a prompt goes in the queue: last, or `first` before what other
/// threads sent.
pub(super) fn place(inner: &Inner, first: bool) -> usize {
    let queued = &inner.queue.prompts;
    first
        .then(|| queued.iter().position(|queued| queued.from.is_some()))
        .flatten()
        .unwrap_or(queued.len())
}

/// A turn starts with a prompt: the user's, which goes on, or another
/// thread's, which counts. Reports count apart: they are what a long run of
/// delegated work is made of.
pub(super) fn prompted(inner: &mut Inner, from: Option<&PromptFrom>) {
    let hold = &mut inner.meta.hold;
    match from {
        None => release(inner),
        Some(from) if from.origin == PromptOrigin::Report => {
            hold.reports = hold.reports.saturating_add(1);
            // It goes on with whatever its children worked for.
            return;
        }
        Some(_) => hold.turns = hold.turns.saturating_add(1),
    }
    if let Some(maker) = &mut inner.meta.maker
        && let Some(task) = &mut maker.task
    {
        let parent = maker.thread;
        task.own = from.is_some_and(|from| from.threads.iter().any(|t| t.session == parent));
    }
}

/// How many queued prompts come from other threads.
pub(super) fn queued_from_threads(inner: &Inner) -> usize {
    let queued = inner.queue.prompts.iter();
    queued.filter(|queued| queued.from.is_some()).count()
}

impl Thread {
    /// Records what waits for the user, when that changed.
    pub(super) fn show_hold(&self, inner: &mut Inner) -> Vec<ThreadRecord> {
        let shown = held(inner).and_then(|reason| {
            // A watch's news is one message, however much it gathered.
            let news = usize::from(!inner.meta.pulls.news.is_empty());
            let waiting =
                self.context.index.due_to(self.id).len() + queued_from_threads(inner) + news;
            let waiting = u32::try_from(waiting).unwrap_or(u32::MAX);
            (waiting > 0).then_some(Held { reason, waiting })
        });
        let before = inner.meta.hold.shown;
        if shown == before {
            return Vec::new();
        }
        inner.meta.hold.shown = shown;
        self.save(inner);
        let mut records: Vec<ThreadRecord> = self
            .append(inner, ThreadEvent::Held(HeldEvent { held: shown }))
            .into_iter()
            .collect();
        // Said once, also to apps that don't know the event.
        let news = shown.filter(|held| before.is_none_or(|before| before.reason != held.reason));
        let text = match news.map(|held| held.reason) {
            Some(HeldReason::Stopped) => {
                "You stopped this thread. What other threads send waits for your next message."
                    .to_owned()
            }
            Some(HeldReason::Turns) => {
                let hold = &inner.meta.hold;
                format!(
                    "Other threads started {} turns here since your last message. What they send now waits for your next message.",
                    hold.turns.saturating_add(hold.reports)
                )
            }
            Some(HeldReason::ServerDied) => {
                "Atur can't tell how its server ended last time, so it didn't take up this thread's work by itself. What other threads reported waits for your next message."
                    .to_owned()
            }
            _ => return records,
        };
        records.extend(self.append(inner, ThreadEvent::Warning(TextEvent { text })));
        records
    }

    /// Holds the thread because the server before this one didn't say that it
    /// stopped.
    pub(in crate::thread) fn hold_after_crash(&self) {
        let mut inner = self.lock();
        hold(&mut inner, HeldReason::ServerDied);
        self.save(&inner);
        self.follow_task(&mut inner);
    }

    #[cfg(test)]
    pub(in crate::thread) fn set_turns(&self, turns: u32, reports: u32) {
        let mut inner = self.lock();
        inner.meta.hold.turns = turns;
        inner.meta.hold.reports = reports;
    }

    /// Whether only the end of the server before this one holds the thread.
    pub(in crate::thread) fn held_by_crash(&self) -> bool {
        held(&self.peek()) == Some(HeldReason::ServerDied)
    }

    /// The user lets other threads' prompts and reports in again, and the
    /// queue go on.
    pub(crate) fn go_on_with_threads(self: &Arc<Self>) -> Result<(), ServerError> {
        let mut inner = self.lock();
        if inner.discarded {
            return Err(ServerError::new(
                ErrorCode::UnknownSession,
                "unknown session",
            ));
        }
        if inner.meta.terminal.is_some() {
            return Err(handed());
        }
        release(&mut inner);
        inner.queue.paused = false;
        self.save(&inner);
        let mut records = Vec::new();
        if !inner.queue.prompts.is_empty() {
            records.extend(self.queue_changed(&mut inner));
            records.extend(self.run_queue(&mut inner));
        }
        self.publish(&mut inner, &records);
        Ok(())
    }
}
