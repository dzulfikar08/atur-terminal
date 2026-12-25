//! Agent threads: requests, and the channel an open thread's records arrive
//! on.

use std::sync::mpsc::Receiver;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use muxy_protocol::{
    AgentDecision, AgentOption, AgentReply, AgentRequest, CONTROL, ChannelId, ErrorCode, Feature,
    Message, QuestionAnswer, ReplyBody, RequestBody, SessionId, SessionInfo, StartFromThread,
    StartThread, ThreadCall, ThreadOpened, ThreadPage, ThreadRecord, ThreadStatus,
};

use crate::routes::{Routes, StreamEvent};
use crate::{Client, ClientError};

/// Starting an agent can take a while: it may install or sign in first.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// Hundreds of conversations, each read from its agent's session file.
const IMPORT_ALL_TIMEOUT: Duration = Duration::from_secs(600);
/// The first listing reads every thread's `meta.json`.
const LIST_THREADS_TIMEOUT: Duration = Duration::from_secs(30);
/// Making a worktree checks out every file of the repository.
const START_IN_WORKTREE_TIMEOUT: Duration = Duration::from_secs(310);
/// Restoring a folder's files takes as long as the folder is big.
const REWIND_TIMEOUT: Duration = Duration::from_secs(180);

/// What an open thread's channel delivers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ThreadStreamEvent {
    /// Records after those the client has, in order.
    Records(Vec<ThreadRecord>),
    /// The channel ended: empty when the thread closed or this side detached,
    /// otherwise why (such as the app falling too far behind).
    Closed(String),
}

impl StreamEvent for ThreadStreamEvent {
    fn ends(&self) -> bool {
        matches!(self, Self::Closed(_))
    }

    fn lost(reason: &str) -> Self {
        Self::Closed(reason.to_owned())
    }
}

pub(crate) type ThreadRoutes = Routes<ThreadStreamEvent>;

/// An open thread's channel. Dropping it detaches.
#[derive(Debug)]
pub struct ThreadLink {
    client: Client,
    channel: ChannelId,
    /// Only `recv` locks it, so the other methods work while it waits.
    events: Mutex<Receiver<ThreadStreamEvent>>,
}

impl Client {
    /// Whether both are the same connection to the server.
    pub fn same_connection(&self, other: &Client) -> bool {
        self.shares_connection(other)
    }

    /// Whether the server runs agent threads.
    pub fn supports_agent_threads(&self) -> bool {
        self.supports(Feature::AGENT_THREADS)
    }

    pub(crate) fn agent(
        &self,
        request: AgentRequest,
        timeout: Option<Duration>,
    ) -> Result<AgentReply, ClientError> {
        if !self.supports_agent_threads() {
            return Err(ClientError::Invalid(ErrorCode::Unsupported));
        }
        let body = RequestBody::Agent(request);
        let reply = match timeout {
            Some(timeout) => self.request_with_timeout(body, timeout)?,
            None => self.request(body)?,
        };
        match reply {
            ReplyBody::Agent(reply) => Ok(reply),
            other => Err(ClientError::UnexpectedReply(Box::new(other))),
        }
    }

    /// The agents the server offers for a new thread.
    pub fn list_agents(&self) -> Result<Vec<AgentOption>, ClientError> {
        match self.agent(AgentRequest::ListAgents, None)? {
            AgentReply::Agents(agents) => Ok(agents),
            other => Err(unexpected(other)),
        }
    }

    /// Starts a thread and its agent, sending `start.prompt` first if set.
    pub fn start_thread(&self, start: StartThread) -> Result<SessionInfo, ClientError> {
        match self.agent(AgentRequest::Start(start), Some(START_TIMEOUT))? {
            AgentReply::Started(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    /// Opens a thread: the reply holds its latest `recent` records (or those
    /// after `after`), and later ones arrive on the link.
    pub fn open_thread(
        &self,
        session: SessionId,
        recent: u16,
        after: Option<u64>,
    ) -> Result<(ThreadOpened, ThreadLink), ClientError> {
        let request = AgentRequest::Open {
            session,
            recent,
            after,
        };
        let opened = match self.agent(request, None)? {
            AgentReply::Opened(opened) => *opened,
            other => return Err(unexpected(other)),
        };
        // Records that came after the reply wait in the routes until now.
        let link = ThreadLink {
            events: Mutex::new(self.thread_routes().claim(opened.channel)),
            client: self.clone(),
            channel: opened.channel,
        };
        Ok((opened, link))
    }

    /// Up to `max` records before `before`, oldest first.
    pub fn thread_history(
        &self,
        session: SessionId,
        before: u64,
        max: u16,
    ) -> Result<ThreadPage, ClientError> {
        match self.agent(
            AgentRequest::History {
                session,
                before,
                max,
            },
            None,
        )? {
            AgentReply::History(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// Sends a prompt; it runs after the current turn if one runs.
    pub fn prompt_thread(&self, session: SessionId, text: String) -> Result<(), ClientError> {
        self.prompt_thread_with(session, text, Vec::new(), false)
    }

    /// Sends a prompt with images; it waits in the thread's queue while a
    /// turn runs, unless it `steer`s the running turn.
    pub fn prompt_thread_with(
        &self,
        session: SessionId,
        text: String,
        images: Vec<muxy_protocol::PromptImage>,
        steer: bool,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::Prompt {
                session,
                text,
                images,
                steer,
            },
            Some(START_TIMEOUT),
        )
    }

    /// Files of the thread's folder matching `query`, best first.
    pub fn find_files(
        &self,
        session: SessionId,
        query: String,
        limit: u16,
    ) -> Result<Vec<String>, ClientError> {
        match self.agent(
            AgentRequest::FindFiles {
                session,
                query,
                limit,
            },
            None,
        )? {
            AgentReply::Files(files) => Ok(files),
            other => Err(unexpected(other)),
        }
    }

    /// Edits, removes or sends now a prompt waiting in the thread's queue.
    pub fn change_queued(
        &self,
        session: SessionId,
        id: u64,
        action: muxy_protocol::QueueAction,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::Queued {
                session,
                id,
                action,
            },
            None,
        )
    }

    /// Stops the running turn.
    pub fn interrupt_thread(&self, session: SessionId) -> Result<(), ClientError> {
        self.accepted(AgentRequest::Interrupt(session), None)
    }

    /// Lets what other threads sent into the thread again after something
    /// held it ([`muxy_protocol::Held`]).
    pub fn go_on_thread(&self, session: SessionId) -> Result<(), ClientError> {
        self.accepted(AgentRequest::GoOn(session), Some(START_TIMEOUT))
    }

    /// Answers a question the thread waits for: one answer per question in
    /// order, or `None` to decline.
    pub fn answer_question(
        &self,
        session: SessionId,
        question: String,
        answers: Option<Vec<QuestionAnswer>>,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::AnswerQuestion {
                session,
                question,
                answers,
            },
            None,
        )
    }

    /// Answers an approval the thread waits for.
    pub fn answer_approval(
        &self,
        session: SessionId,
        approval: String,
        decision: AgentDecision,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::Answer {
                session,
                approval,
                decision,
            },
            None,
        )
    }

    /// Hands a thread to a new terminal session of its project, which
    /// continues the conversation in the agent's own interface. Returns the
    /// terminal; the thread takes no prompts until it is taken back.
    pub fn open_thread_in_terminal(&self, session: SessionId) -> Result<SessionInfo, ClientError> {
        self.started(AgentRequest::OpenInTerminal(session))
    }

    /// Another app's conversations on the server's computer that a thread
    /// can continue (T3 Code's), newest first.
    pub fn list_imports(&self) -> Result<Vec<muxy_protocol::ImportableThread>, ClientError> {
        match self.agent(AgentRequest::ListImports, None)? {
            AgentReply::Imports(imports) => Ok(imports),
            other => Err(unexpected(other)),
        }
    }

    /// The scheduled tasks of T3 Code on the server's computer, read only.
    pub fn scheduled_tasks(&self) -> Result<Vec<muxy_protocol::ScheduledTask>, ClientError> {
        match self.agent(AgentRequest::ListScheduledTasks, None)? {
            AgentReply::ScheduledTasks(tasks) => Ok(tasks),
            other => Err(unexpected(other)),
        }
    }

    /// Continues one of [`Client::list_imports`]'s conversations as a thread
    /// of `import.project`, or finds the thread that already does. Returns
    /// the thread.
    pub fn import_thread(
        &self,
        import: muxy_protocol::ImportThread,
    ) -> Result<SessionInfo, ClientError> {
        match self.agent(AgentRequest::Import(import), Some(START_TIMEOUT))? {
            AgentReply::Started(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    /// Continues everything T3 Code has on the server's computer: its
    /// projects, with their icons, and its conversations as threads whose
    /// agents start at their first prompt.
    pub fn import_all(&self) -> Result<muxy_protocol::ImportSummary, ClientError> {
        match self.agent(AgentRequest::ImportAll, Some(IMPORT_ALL_TIMEOUT))? {
            AgentReply::ImportedAll(summary) => Ok(summary),
            other => Err(unexpected(other)),
        }
    }

    /// Every thread of every project, most recently active first.
    pub fn list_threads(&self) -> Result<Vec<muxy_protocol::ThreadListing>, ClientError> {
        match self.agent(AgentRequest::ListThreads, Some(LIST_THREADS_TIMEOUT))? {
            AgentReply::Threads(threads) => Ok(threads),
            other => Err(unexpected(other)),
        }
    }

    /// Continues a terminal's agent as a thread and ends the terminal: a
    /// thread's own terminal goes back to its thread, a terminal running
    /// Claude Code or Codex becomes a new thread. Returns the thread.
    pub fn thread_from_terminal(&self, terminal: SessionId) -> Result<SessionInfo, ClientError> {
        self.started(AgentRequest::FromTerminal(terminal))
    }

    /// Links a thread to something outside it, such as the issue it works
    /// on, or removes its link with `None`. Open channels get a
    /// [`muxy_protocol::ThreadEvent::Linked`] record.
    pub fn set_thread_link(
        &self,
        session: SessionId,
        link: Option<muxy_protocol::ThreadLink>,
    ) -> Result<(), ClientError> {
        self.accepted(AgentRequest::SetLink { session, link }, None)
    }

    /// Renames a thread. The title stays the user's: titles the agent
    /// reports afterwards are dropped. Open channels get a
    /// [`muxy_protocol::ThreadEvent::Title`] record.
    pub fn rename_thread(&self, session: SessionId, title: String) -> Result<(), ClientError> {
        self.accepted(AgentRequest::SetTitle { session, title }, None)
    }

    /// Takes a thread back to just before one of the user's prompts
    /// (`prompt`, its record number) and, with `text`, sends an edited prompt
    /// from there; with `restore_files` the folder's files go back too, after
    /// the server saved how they are. Open channels get a
    /// [`muxy_protocol::ThreadEvent::Rewound`] record. Only for a prompt whose
    /// [`muxy_protocol::CheckpointEvent`] allows it, and not while the agent
    /// works.
    pub fn rewind_thread(
        &self,
        session: SessionId,
        prompt: u64,
        restore_files: bool,
        text: Option<String>,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::Rewind {
                session,
                prompt,
                restore_files,
                text,
            },
            Some(REWIND_TIMEOUT),
        )
    }

    /// Puts the files of a thread's folder back to how they were in the copy
    /// `saved` (the reference of a [`muxy_protocol::ThreadEvent::Rewound`]
    /// record), after the server saved how they are now. The conversation is
    /// not changed. Not while the agent works.
    pub fn restore_thread_files(
        &self,
        session: SessionId,
        saved: String,
    ) -> Result<(), ClientError> {
        self.accepted(
            AgentRequest::RestoreFiles { session, saved },
            Some(REWIND_TIMEOUT),
        )
    }

    /// Starts a thread that continues from the end of the turn of `session`
    /// that holds record `at_record`. Returns the new thread, which shares
    /// the original's folder; the original is not changed.
    pub fn fork_thread(
        &self,
        session: SessionId,
        at_record: u64,
    ) -> Result<SessionInfo, ClientError> {
        self.started(AgentRequest::Fork { session, at_record })
    }

    /// Sets the model, effort, fast mode and access of a thread's agent from
    /// its next turn on. Open channels get a
    /// [`muxy_protocol::ThreadEvent::Configured`] record.
    pub fn configure_thread(
        &self,
        session: SessionId,
        settings: muxy_protocol::ThreadSettings,
    ) -> Result<(), ClientError> {
        self.accepted(AgentRequest::Configure { session, settings }, None)
    }

    /// An image a record of the thread refers to
    /// ([`muxy_protocol::ThreadEvent::Image`]), or its thumbnail, as WebP
    /// bytes, read in pieces.
    pub fn read_thread_image(
        &self,
        session: SessionId,
        hash: &str,
        thumbnail: bool,
    ) -> Result<Vec<u8>, ClientError> {
        /// More than any image a server stores, WebP of at most 16383
        /// pixels a side at quality 80.
        const MAX_IMAGE: u64 = 256 * 1024 * 1024;
        let mut bytes = Vec::new();
        let mut size = None;
        loop {
            let request = AgentRequest::Blob {
                session,
                hash: hash.to_owned(),
                thumbnail,
                offset: bytes.len() as u64,
            };
            let chunk = match self.agent(request, None)? {
                AgentReply::Blob(chunk) => chunk,
                other => return Err(unexpected(other)),
            };
            // A piece from elsewhere, one that stops short, or a size that
            // changes or can't be an image ends it.
            let total = *size.get_or_insert(chunk.total);
            if chunk.offset != bytes.len() as u64
                || chunk.total != total
                || total > MAX_IMAGE
                || (chunk.bytes.is_empty() && chunk.offset < total)
            {
                return Err(unexpected(AgentReply::Blob(chunk)));
            }
            bytes.extend_from_slice(&chunk.bytes);
            if bytes.len() as u64 >= total {
                return Ok(bytes);
            }
        }
    }

    fn started(&self, request: AgentRequest) -> Result<SessionInfo, ClientError> {
        match self.agent(request, Some(START_TIMEOUT))? {
            AgentReply::Started(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    fn accepted(
        &self,
        request: AgentRequest,
        timeout: Option<Duration>,
    ) -> Result<(), ClientError> {
        match self.agent(request, timeout)? {
            AgentReply::Accepted => Ok(()),
            other => Err(unexpected(other)),
        }
    }
}

/// What a thread's agent does through Atur's tools, as `thread`.
impl Client {
    fn as_thread(
        &self,
        thread: SessionId,
        call: ThreadCall,
        timeout: Duration,
    ) -> Result<AgentReply, ClientError> {
        self.agent(AgentRequest::AsThread { thread, call }, Some(timeout))
    }

    /// Starts a thread with `thread`'s agent and access.
    pub fn start_from_thread(
        &self,
        thread: SessionId,
        start: StartFromThread,
    ) -> Result<SessionInfo, ClientError> {
        let timeout = if start.worktree.is_some() {
            START_IN_WORKTREE_TIMEOUT
        } else {
            START_TIMEOUT
        };
        match self.as_thread(thread, ThreadCall::Start(Box::new(start)), timeout)? {
            AgentReply::Started(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    /// Prompts the thread `to`, whose access must not be above `thread`'s.
    pub fn send_from_thread(
        &self,
        thread: SessionId,
        to: SessionId,
        text: String,
        steer: bool,
    ) -> Result<(), ClientError> {
        match self.as_thread(thread, ThreadCall::Send { to, text, steer }, START_TIMEOUT)? {
            AgentReply::Accepted => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Stops the turn of a thread `thread` delegated to; `cancel` also ends
    /// its background work.
    pub fn stop_child_thread(
        &self,
        thread: SessionId,
        child: SessionId,
        cancel: bool,
    ) -> Result<(), ClientError> {
        match self.as_thread(thread, ThreadCall::Stop { child, cancel }, START_TIMEOUT)? {
            AgentReply::Accepted => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// How `threads` stand, in the same order; `take` takes the reports of
    /// `thread`'s children among them.
    pub fn thread_statuses(
        &self,
        thread: SessionId,
        threads: Vec<SessionId>,
        take: bool,
    ) -> Result<Vec<ThreadStatus>, ClientError> {
        let asked = threads.len();
        match self.as_thread(thread, ThreadCall::Status { threads, take }, START_TIMEOUT)? {
            AgentReply::Statuses(statuses) if statuses.len() == asked => Ok(statuses),
            other => Err(unexpected(other)),
        }
    }
}

pub(crate) fn unexpected(reply: AgentReply) -> ClientError {
    ClientError::UnexpectedReply(Box::new(ReplyBody::Agent(reply)))
}

impl ThreadLink {
    pub fn channel(&self) -> ChannelId {
        self.channel
    }

    /// Blocks for the next event; `None` once the channel ended.
    pub fn recv(&self) -> Option<ThreadStreamEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv()
            .ok()
    }

    /// Reports the records through `seq` handled, which lets the server
    /// send more.
    pub fn ack(&self, seq: u64) {
        let _ = self.client.send_message(
            CONTROL,
            &Message::FrameAck {
                channel: self.channel,
                seq,
            },
        );
    }

    /// Detaches from the thread. Later calls and the drop do nothing more.
    pub fn close(&self) {
        let routes = self.client.thread_routes();
        if routes.is_released(self.channel) {
            return;
        }
        routes.release(self.channel);
        self.client
            .request_async(
                RequestBody::Detach(self.channel),
                Duration::from_secs(5),
                |body| match body {
                    ReplyBody::Detached => Ok(()),
                    body => Err(ClientError::UnexpectedReply(Box::new(body))),
                },
            )
            .on_complete(|_| ());
    }
}

impl Drop for ThreadLink {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_before_the_claim_are_kept_and_the_end_closes_the_stream() {
        let routes = ThreadRoutes::default();
        let channel = ChannelId(9);
        routes.deliver(channel, ThreadStreamEvent::Records(Vec::new()));
        let events = routes.claim(channel);
        routes.deliver(channel, ThreadStreamEvent::Closed("behind".into()));
        routes.deliver(channel, ThreadStreamEvent::Records(Vec::new()));
        assert_eq!(
            events.try_recv(),
            Ok(ThreadStreamEvent::Records(Vec::new()))
        );
        assert_eq!(
            events.try_recv(),
            Ok(ThreadStreamEvent::Closed("behind".into()))
        );
        assert!(events.try_recv().is_err());
        assert!(routes.is_released(channel));
    }
}
