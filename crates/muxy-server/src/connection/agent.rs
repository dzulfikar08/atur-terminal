//! Agent thread requests of one connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use muxy_protocol::{AgentReply, AgentRequest, ChannelId, ErrorCode, ReplyBody, RequestId};

use super::outbox::Outbox;
use crate::{Registry, ServerError};

/// Whether a request waits for GitHub: a thread's pull requests.
pub(super) fn waits_for_github(request: &AgentRequest) -> bool {
    matches!(
        request,
        AgentRequest::PullRequests { .. }
            | AgentRequest::AsThread {
                call: muxy_protocol::ThreadCall::PullRequest(_),
                ..
            }
    )
}

/// The reply to a request that only has to be handed to the thread.
fn accepted(result: Result<(), ServerError>) -> Result<AgentReply, ServerError> {
    result.map(|()| AgentReply::Accepted)
}

/// Answers a request, or `None` when the thread queued the reply itself
/// (`Open`, whose reply must precede the channel's records).
pub(super) fn request(
    request: AgentRequest,
    id: RequestId,
    registry: &Registry,
    outbox: &Arc<Outbox>,
    last_channel: &AtomicU32,
) -> Result<Option<ReplyBody>, ServerError> {
    let reply = match request {
        AgentRequest::ListAgents => AgentReply::Agents(registry.agent_options()),
        AgentRequest::Start(start) => {
            AgentReply::Started(registry.start_thread(&start, Some(outbox))?)
        }
        AgentRequest::Open {
            session,
            recent,
            after,
        } => {
            open(session, recent, after, id, registry, outbox, last_channel)?;
            return Ok(None);
        }
        AgentRequest::History {
            session,
            before,
            max,
        } => AgentReply::History(registry.thread(session)?.history(before, max)?),
        AgentRequest::Prompt {
            session,
            text,
            images,
            steer,
        } => {
            let thread = registry.thread(session)?;
            registry.release_lost_terminal(session, &thread);
            thread.prompt_with(&text, images, steer)?;
            AgentReply::Accepted
        }
        AgentRequest::FindFiles {
            session,
            query,
            limit,
        } => AgentReply::Files(registry.find_thread_files(session, &query, limit)?),
        AgentRequest::Queued {
            session,
            id,
            action,
        } => accepted(registry.thread(session)?.queued(id, action))?,
        AgentRequest::GoOn(session) => accepted(registry.go_on(session))?,
        AgentRequest::Interrupt(session) => accepted(registry.thread(session)?.interrupt())?,
        AgentRequest::Answer {
            session,
            approval,
            decision,
        } => {
            registry.thread(session)?.answer(&approval, decision)?;
            AgentReply::Accepted
        }
        AgentRequest::AnswerQuestion {
            session,
            question,
            answers,
        } => accepted(
            registry
                .thread(session)?
                .answer_question(&question, answers),
        )?,
        AgentRequest::OpenInTerminal(session) => {
            AgentReply::Started(registry.open_thread_in_terminal(session, Some(outbox))?)
        }
        AgentRequest::FromTerminal(terminal) => {
            AgentReply::Started(registry.thread_from_terminal(terminal, Some(outbox))?)
        }
        AgentRequest::Configure { session, settings } => {
            accepted(registry.thread(session)?.configure(settings))?
        }
        AgentRequest::SetLink { session, link } => {
            accepted(registry.thread(session)?.set_link(link))?
        }
        AgentRequest::SetTitle { session, title } => {
            accepted(registry.thread(session)?.set_title(&title))?
        }
        request @ (AgentRequest::Rewind { .. }
        | AgentRequest::Fork { .. }
        | AgentRequest::RestoreFiles { .. }) => going_back(request, registry, outbox)?,
        AgentRequest::Blob {
            session,
            hash,
            thumbnail,
            offset,
        } => AgentReply::Blob(registry.thread_image(session, &hash, thumbnail, offset)?),
        AgentRequest::ListImports => AgentReply::Imports(registry.importable_threads()?),
        AgentRequest::ImportAll => AgentReply::ImportedAll(registry.import_all()?),
        AgentRequest::ListScheduledTasks => AgentReply::ScheduledTasks(registry.scheduled_tasks()?),
        AgentRequest::AsThread { thread, call } => registry.as_thread(thread, call)?,
        AgentRequest::PullRequests { session, call } => {
            registry.thread_pull_requests(session, call)?
        }
        AgentRequest::ListThreads => AgentReply::Threads(registry.list_threads()),
        AgentRequest::Import(import) => {
            AgentReply::Started(registry.import_thread(&import, Some(outbox))?)
        }
    };
    Ok(Some(ReplyBody::Agent(reply)))
}

/// Going back in a thread, forking it, or putting its files back.
fn going_back(
    request: AgentRequest,
    registry: &Registry,
    outbox: &Arc<Outbox>,
) -> Result<AgentReply, ServerError> {
    match request {
        AgentRequest::Rewind {
            session,
            prompt,
            restore_files,
            text,
        } => {
            let thread = registry.thread(session)?;
            registry.release_lost_terminal(session, &thread);
            accepted(thread.rewind(prompt, restore_files, text))
        }
        AgentRequest::Fork { session, at_record } => Ok(AgentReply::Started(
            registry.fork_thread(session, at_record, Some(outbox))?,
        )),
        AgentRequest::RestoreFiles { session, saved } => {
            accepted(registry.thread(session)?.restore_saved(&saved))
        }
        _ => Err(ServerError::new(
            ErrorCode::BadRequest,
            "not a request to go back",
        )),
    }
}

/// Opens a thread's event channel for the connection; the thread queues the
/// reply itself, before the channel's records.
fn open(
    session: muxy_protocol::SessionId,
    recent: u16,
    after: Option<u64>,
    id: RequestId,
    registry: &Registry,
    outbox: &Arc<Outbox>,
    last_channel: &AtomicU32,
) -> Result<(), ServerError> {
    let thread = registry.thread(session)?;
    registry.release_lost_terminal(session, &thread);
    let channel = ChannelId(
        last_channel
            .try_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                last.checked_add(1)
            })
            .map_err(|_| ServerError::new(ErrorCode::BadRequest, "channel IDs exhausted"))?
            + 1,
    );
    thread.open(outbox, channel, id, recent, after)
}
