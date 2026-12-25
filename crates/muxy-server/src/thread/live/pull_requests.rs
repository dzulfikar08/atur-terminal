//! A thread's pull requests: its links, kept in `meta.json`, and the news a
//! watch wakes it with.

use std::sync::Arc;

use muxy_protocol::{
    ErrorCode, PromptFrom, PromptOrigin, PromptSource, PullRequestsEvent, ThreadEvent, ThreadRecord,
};

use super::super::pull_requests::Pulls;
use super::{FromThread, Thread, busy, hold, save_meta};
use crate::ServerError;

impl Thread {
    /// Its pull requests as saved.
    pub(crate) fn pulls(&self) -> Pulls {
        self.peek().meta.pulls.clone()
    }

    /// Changes its pull requests, saves them and, when the links changed,
    /// tells open channels.
    pub(crate) fn change_pulls<R>(
        &self,
        change: impl FnOnce(&mut Pulls) -> Result<R, ServerError>,
    ) -> Result<R, ServerError> {
        let mut inner = self.peek();
        if inner.discarded {
            return Err(ServerError::unknown_session(self.id));
        }
        let before = inner.meta.pulls.clone();
        let result = change(&mut inner.meta.pulls)?;
        if inner.meta.pulls == before {
            return Ok(result);
        }
        if let Err(error) = save_meta(&inner.folder, &inner.meta) {
            inner.meta.pulls = before;
            return Err(super::super::storage(&error));
        }
        self.context.index.update(&inner.meta);
        let mut records: Vec<ThreadRecord> = Vec::new();
        let linked = inner.meta.pulls.listed();
        if linked != before.listed() {
            records.extend(self.append(
                &mut inner,
                ThreadEvent::PullRequests(PullRequestsEvent { linked }),
            ));
        }
        // News held for the user counts in what waits for them.
        if inner.meta.pulls.news.is_empty() != before.news.is_empty() {
            records.extend(self.show_hold(&mut inner));
        }
        self.publish(&mut inner, &records);
        Ok(result)
    }

    /// Whether its news waits only for the running turn or queue to end,
    /// not for the user.
    pub(crate) fn awaits_pull_news(&self) -> bool {
        let inner = self.peek();
        !inner.meta.pulls.news.is_empty()
            && hold::held(&inner).is_none()
            && !inner.queue.paused
            && inner.meta.terminal.is_none()
    }

    /// Tells the agent what its watched pull requests' news is, as one
    /// message, when the thread takes one now: no turn, nothing queued, not
    /// held for the user (a Stop, too many turns from elsewhere, a server
    /// that died), not in a terminal. Otherwise the news waits, saved.
    /// Whether it was sent.
    pub(crate) fn deliver_pull_news(self: &Arc<Self>) -> bool {
        let news = {
            let mut inner = self.peek();
            if inner.discarded
                || inner.meta.pulls.news.is_empty()
                || inner.meta.terminal.is_some()
                || hold::held(&inner).is_some()
                || inner.queue.paused
                || busy(&inner)
                || inner.turn
                || !inner.queue.prompts.is_empty()
            {
                return false;
            }
            let news = std::mem::take(&mut inner.meta.pulls.news);
            // Taken before it is sent: news is told at most once, even when
            // the server dies right after.
            if let Err(error) = save_meta(&inner.folder, &inner.meta) {
                log::error!("thread {:x}: {error}", self.id.get());
                inner.meta.pulls.news = news;
                return false;
            }
            self.context.index.update(&inner.meta);
            news
        };
        let title = news
            .iter()
            .filter_map(|block| block.split_once(' ').map(|(pr, _)| pr))
            .collect::<Vec<_>>()
            .join(", ");
        let sender = FromThread {
            from: PromptFrom {
                origin: PromptOrigin::PullRequest,
                threads: vec![PromptSource {
                    session: self.id,
                    title: crate::git::pulls::cut(&title, 200),
                    report: 0,
                }],
            },
            // The thread's own watch: it takes what it asked for.
            rank: u8::MAX,
        };
        match self.prompt_from(&news.join("\n\n"), sender, false) {
            Ok(()) => true,
            Err(error) => {
                log::warn!(
                    "thread {:x} keeps its pull request news: {}",
                    self.id.get(),
                    error.message()
                );
                // Nothing reached the agent: it is news still.
                let _ = self.change_pulls(|pulls| {
                    let later = std::mem::take(&mut pulls.news);
                    pulls.news = news;
                    pulls.news.extend(later);
                    Ok::<_, ServerError>(())
                });
                false
            }
        }
    }
}

/// Refused for a thread that links too many.
pub(crate) fn too_many() -> ServerError {
    ServerError::new(
        ErrorCode::BadRequest,
        format!(
            "A thread links at most {} pull requests; unlink one first.",
            muxy_protocol::MAX_THREAD_PULL_REQUESTS
        ),
    )
}
