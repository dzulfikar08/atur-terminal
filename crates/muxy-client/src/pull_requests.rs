//! A thread's pull requests: how they stand, linking, watching and merging,
//! and what its agent does with them through Atur's tools.

use std::time::Duration;

use muxy_protocol::{
    AgentReply, AgentRequest, PullRequestCall, PullRequestMerge, SessionId, ThreadCall,
    ThreadPullRequests,
};

use crate::thread::unexpected;
use crate::{Client, ClientError};

/// Reading many pull requests, or GitHub being slow, takes a while; a merge
/// reads before and after.
const TIMEOUT: Duration = Duration::from_secs(150);
/// Creating pushes the branch first.
const CREATE_TIMEOUT: Duration = Duration::from_secs(200);

impl Client {
    /// The thread's pull requests and how they stand, or what a link, an
    /// unlink or a watch made of them.
    pub fn thread_pull_requests(
        &self,
        session: SessionId,
        call: PullRequestCall,
    ) -> Result<ThreadPullRequests, ClientError> {
        match self.agent(AgentRequest::PullRequests { session, call }, Some(TIMEOUT))? {
            AgentReply::PullRequests(reply) => Ok(*reply),
            other => Err(unexpected(other)),
        }
    }

    /// Merges a pull request linked to the thread, only at the head the
    /// merge names; says what was done.
    pub fn merge_thread_pull_request(
        &self,
        session: SessionId,
        merge: PullRequestMerge,
    ) -> Result<String, ClientError> {
        let call = PullRequestCall::Merge(merge);
        match self.agent(AgentRequest::PullRequests { session, call }, Some(TIMEOUT))? {
            AgentReply::Text(text) => Ok(text),
            other => Err(unexpected(other)),
        }
    }

    /// What `thread`'s agent does with pull requests: the reply as the
    /// server gives it.
    pub fn pull_request_as_thread(
        &self,
        thread: SessionId,
        call: PullRequestCall,
    ) -> Result<AgentReply, ClientError> {
        let timeout = if matches!(call, PullRequestCall::Create(_)) {
            CREATE_TIMEOUT
        } else {
            TIMEOUT
        };
        self.agent(
            AgentRequest::AsThread {
                thread,
                call: ThreadCall::PullRequest(call),
            },
            Some(timeout),
        )
    }
}
