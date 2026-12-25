//! The interface every protocol adapter offers.

use serde_json::Value;

use crate::{
    AcpAdapter, AgentKind, AgentSpec, ApprovalId, ClaudeAdapter, CodexAdapter, Decision,
    QuestionAnswer, QuestionId, ThreadEvent, UserPrompt,
};

/// What handling one input produced: events for the apps and JSON messages to
/// write to the agent, in order.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    pub events: Vec<ThreadEvent>,
    pub send: Vec<Value>,
}

impl Step {
    pub(crate) fn event(&mut self, event: ThreadEvent) {
        self.events.push(event);
    }

    pub(crate) fn send(&mut self, message: Value) {
        self.send.push(message);
    }

    /// Appends another step's events and messages, in order.
    pub(crate) fn merge(&mut self, other: Step) {
        self.events.extend(other.events);
        self.send.extend(other.send);
    }
}

/// One agent protocol, without I/O.
///
/// The runner writes [`Adapter::start`]'s messages when the process starts,
/// then feeds every JSON line the agent prints to [`Adapter::receive`]. User
/// actions go through the other methods. Prompts sent before the agent is
/// ready are queued by the adapter.
pub trait Adapter: Send {
    fn start(&mut self) -> Step;
    fn receive(&mut self, message: Value) -> Step;
    /// Sends a prompt, or queues it while a turn runs.
    fn submit(&mut self, prompt: UserPrompt) -> Step;
    /// Gives the running turn more to go on: the agent reads it during the
    /// turn where it can, or else the turn stops and the prompt runs next.
    /// Without a running turn it is a prompt like any other.
    fn steer(&mut self, prompt: UserPrompt) -> Step;
    /// Sends a prompt of text only.
    fn prompt(&mut self, text: &str) -> Step {
        self.submit(UserPrompt::text(text))
    }
    /// Stop the running turn. Does nothing when no turn runs.
    fn interrupt(&mut self) -> Step;
    /// Answer an approval. Unknown or already answered IDs do nothing.
    fn answer(&mut self, approval: &ApprovalId, decision: Decision) -> Step;
    /// Answer a question, or decline it with `None`. Unknown or already
    /// answered IDs do nothing. Agents that ask nothing keep this default.
    fn answer_question(
        &mut self,
        _question: &QuestionId,
        _answers: Option<Vec<QuestionAnswer>>,
    ) -> Step {
        Step::default()
    }
    /// Changes the running agent's model, effort, fast mode and access to the
    /// spec's from its next turn on, without starting it again. Returns
    /// whether it took all of it; a restart does the rest. Agents that can't
    /// keep this default.
    fn configure(&mut self, _spec: &AgentSpec) -> (Step, bool) {
        (Step::default(), false)
    }
    /// Gives the running agent the spec's access at once, also during a
    /// turn, for a lower one. Agents that take it with their next turn keep
    /// this default.
    fn restrict(&mut self, _spec: &AgentSpec) -> Step {
        Step::default()
    }
    /// The agent's process ended: the running turn and every queued prompt
    /// end as failed, approvals are withdrawn, and later prompts fail.
    fn closed(&mut self) -> Step;
}

/// A prompt that could not run: it still gets a start and an end, so every
/// prompt shows up as one turn.
pub(crate) fn fail_prompt(step: &mut Step, reason: &str) {
    step.event(ThreadEvent::TurnStarted);
    step.event(ThreadEvent::TurnFinished(crate::TurnOutcome::Failed(
        reason.to_owned(),
    )));
}

/// Ends prompts that waited for a turn which was interrupted: the user
/// stopped the agent, not just its current turn.
pub(crate) fn drop_queued<T>(step: &mut Step, queued: &mut Vec<T>) {
    for _ in queued.drain(..) {
        step.event(ThreadEvent::TurnStarted);
        step.event(ThreadEvent::TurnFinished(crate::TurnOutcome::Interrupted));
    }
}

pub(crate) const EXITED: &str = "The agent exited";

/// Withdraws every pending approval, when its turn ended.
pub(crate) fn resolve_all<T>(
    step: &mut Step,
    approvals: &mut std::collections::HashMap<ApprovalId, T>,
) {
    for (id, _) in approvals.drain() {
        step.event(ThreadEvent::ApprovalResolved(id));
    }
}

/// Withdraws every pending question, when its turn ended.
pub(crate) fn resolve_questions<T>(
    step: &mut Step,
    questions: &mut std::collections::HashMap<QuestionId, T>,
) {
    for (id, _) in questions.drain() {
        step.event(ThreadEvent::QuestionResolved(id));
    }
}

/// The adapter for a spec's protocol.
pub fn adapter_for(spec: &AgentSpec) -> Box<dyn Adapter> {
    match spec.kind {
        AgentKind::Claude => Box::new(ClaudeAdapter::for_spec(spec)),
        AgentKind::Codex => Box::new(CodexAdapter::new(spec)),
        AgentKind::Acp => Box::new(AcpAdapter::new(spec)),
    }
}
