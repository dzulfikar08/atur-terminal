//! A thread's pull requests: the ones it links to, how they stand on the
//! forge, and what the app and the thread's agent do with them. Everything
//! goes through the GitHub CLI of the server's computer; no token travels.
//! See "Pull requests" in `docs/tech/agent-threads.md`.

use minicbor::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::wire::cbor::open_enum;
use crate::{ErrorCode, GitMergeMethod, GitPullRequestFilter, OperationId};

/// The most pull requests one thread links to.
pub const MAX_THREAD_PULL_REQUESTS: usize = 16;
/// The most checks one [`PullRequestStatus`] lists.
pub const MAX_PULL_REQUEST_CHECKS: usize = 256;
/// The longest title, branch, check name or detail in a status.
pub const MAX_PULL_REQUEST_TEXT: usize = 1024;
/// The longest text answered to an agent ([`crate::AgentReply::Text`]).
pub const MAX_PULL_REQUEST_REPLY: usize = 128 * 1024;
/// The longest body or comment an agent sends.
pub const MAX_PULL_REQUEST_BODY: usize = 64 * 1024;

/// A pull request by the repository it was opened in (its base, never a
/// fork it comes from) and its number. Every action names it whole, so
/// nothing ever resolves the repository from a folder's remotes.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestRef {
    /// `host/owner/name`, such as `github.com/acme/atur`.
    #[n(0)]
    pub repository: String,
    #[n(1)]
    pub number: u64,
}

impl PullRequestRef {
    /// `owner/name#number`, for people.
    #[must_use]
    pub fn short(&self) -> String {
        let name = self
            .repository
            .split_once('/')
            .map_or(self.repository.as_str(), |(_, name)| name);
        format!("{name}#{}", self.number)
    }

    /// Its page.
    #[must_use]
    pub fn url(&self) -> String {
        format!("https://{}/pull/{}", self.repository, self.number)
    }

    /// The reference a pull request page names, such as
    /// `https://github.com/acme/atur/pull/12`.
    #[must_use]
    pub fn from_url(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("https://")?;
        let mut parts = rest.trim_end_matches('/').split('/');
        let (host, owner, name, kind, number) = (
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
        );
        if parts.next().is_some() || kind != "pull" {
            return None;
        }
        let found = Self {
            repository: format!("{}/{owner}/{name}", host.to_ascii_lowercase()),
            number: number.parse().ok()?,
        };
        found.validate().is_ok().then_some(found)
    }

    /// A host of letters, digits, `.` and `-`, then an owner and a name of
    /// letters, digits, `.`, `_` and `-`; a number above 0.
    pub fn validate(&self) -> Result<(), ErrorCode> {
        if self.number == 0 || !is_repository(&self.repository) {
            return Err(ErrorCode::BadRequest);
        }
        Ok(())
    }
}

/// Whether `text` is `host/owner/name`.
#[must_use]
pub fn is_repository(text: &str) -> bool {
    let mut parts = text.split('/');
    let (Some(host), Some(owner), Some(name), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let segment = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part.len() <= 100
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && host
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-.".contains(&byte))
        && segment(owner)
        && segment(name)
}

/// Whether `text` names a whole commit: 40 or 64 hexadecimal digits, never
/// a prefix that could stand for another one.
#[must_use]
pub fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

open_enum! {
    /// How a pull request came to be linked to a thread.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum PullRequestSource {
        /// The user, or the agent through `pull_request_link`.
        Linked = 0,
        /// The thread's agent created it.
        Created = 1,
        /// The thread's branch has it.
        Branch = 2,
    }
}

/// A pull request a thread links to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct LinkedPullRequest {
    #[n(0)]
    pub pr: PullRequestRef,
    #[n(1)]
    pub source: PullRequestSource,
    /// The server wakes the thread with news of it.
    #[n(2)]
    pub watch: bool,
}

/// How a thread's pull request stood when the server last read it, for
/// lists of threads ([`crate::ThreadListing::pull_request`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestBadge {
    #[n(0)]
    pub number: u64,
    #[n(1)]
    pub state: PullRequestState,
    /// Failed if any failed, else pending if any run, else passed; `None`
    /// without checks.
    #[n(2)]
    pub checks: Option<CheckState>,
}

impl PullRequestStatus {
    /// It, as lists of threads show it.
    #[must_use]
    pub fn badge(&self, number: u64) -> PullRequestBadge {
        let (pending, passed, failed) = self.check_counts();
        PullRequestBadge {
            number,
            state: self.state,
            checks: if failed > 0 {
                Some(CheckState::Failed)
            } else if pending > 0 {
                Some(CheckState::Pending)
            } else if passed > 0 {
                Some(CheckState::Passed)
            } else {
                None
            },
        }
    }
}

/// The thread's linked pull requests changed
/// ([`crate::ThreadEvent::PullRequests`]): all of them.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestsEvent {
    #[n(0)]
    pub linked: Vec<LinkedPullRequest>,
}

open_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum PullRequestState {
        Open = 0,
        Draft = 1,
        Merged = 2,
        Closed = 3,
    }
}

open_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum CheckState {
        /// Queued or running.
        Pending = 0,
        Passed = 1,
        Failed = 2,
        /// Skipped or neutral: neither holds the pull request up.
        Skipped = 3,
    }
}

open_enum! {
    /// What the reviews required by the repository say.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum ReviewDecision {
        /// The repository requires no review, or nobody decided yet.
        None = 0,
        ReviewRequired = 1,
        Approved = 2,
        ChangesRequested = 3,
    }
}

/// One check of the pull request's head commit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestCheck {
    #[n(0)]
    pub name: String,
    #[n(1)]
    pub state: CheckState,
    /// Its page, always `https://`.
    #[n(2)]
    pub url: Option<String>,
}

/// How a pull request stands on the forge.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestStatus {
    #[n(0)]
    pub title: String,
    #[n(1)]
    pub state: PullRequestState,
    #[n(2)]
    pub head_branch: String,
    /// The commit a merge must name ([`PullRequestMerge::expected_head`]).
    #[n(3)]
    pub head_oid: String,
    #[n(4)]
    pub base_branch: String,
    /// `owner/name` of the repository the head branch is in: another than
    /// the pull request's own for a fork.
    #[n(5)]
    pub head_repository: String,
    #[n(6)]
    pub checks: Vec<PullRequestCheck>,
    #[n(7)]
    pub review: ReviewDecision,
    /// Review threads nobody resolved.
    #[n(8)]
    pub unresolved: u32,
    /// `Some(false)` when it conflicts with its base; `None` while the forge
    /// works it out.
    #[n(9)]
    pub mergeable: Option<bool>,
    /// The merge methods the repository allows.
    #[n(10)]
    pub merge_methods: Vec<GitMergeMethod>,
    /// When the server read it, in Unix milliseconds.
    #[n(11)]
    pub fetched: u64,
}

impl PullRequestStatus {
    /// How many checks are in each state: pending, passed, failed.
    #[must_use]
    pub fn check_counts(&self) -> (usize, usize, usize) {
        let count = |state| self.checks.iter().filter(|c| c.state == state).count();
        (
            count(CheckState::Pending),
            count(CheckState::Passed),
            count(CheckState::Failed),
        )
    }
}

open_enum! {
    /// Why the server can't say how pull requests stand.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum PullRequestProblem {
        /// `gh` is not installed on the server's computer.
        NoCli = 0,
        /// `gh` is not signed in (`gh auth login`).
        SignedOut = 1,
        /// GitHub can't be reached.
        Offline = 2,
        /// GitHub's rate limit is used up for now.
        RateLimited = 3,
        /// Anything else; `detail` says what.
        Failed = 4,
    }
}

/// A linked pull request and how it stands, when known.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadPullRequest {
    #[n(0)]
    pub linked: LinkedPullRequest,
    /// `None` until the server could read it.
    #[n(1)]
    pub status: Option<PullRequestStatus>,
}

/// A thread's pull requests ([`crate::AgentReply::PullRequests`]).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct ThreadPullRequests {
    #[n(0)]
    pub pull_requests: Vec<ThreadPullRequest>,
    /// Why some or all of them couldn't be read now.
    #[n(1)]
    pub problem: Option<PullRequestProblem>,
    #[n(2)]
    pub detail: String,
    /// In how many seconds asking again may bring news: soon while checks
    /// run, later otherwise or after a problem.
    #[n(3)]
    pub again: u32,
}

/// A merge, bound to what the one who asked saw.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestMerge {
    #[n(0)]
    pub pr: PullRequestRef,
    #[n(1)]
    pub method: GitMergeMethod,
    /// The head commit: the merge is refused when the pull request is at
    /// another one, also by the forge itself.
    #[n(2)]
    pub expected_head: String,
    /// The same operation asked again (a retry after a timeout) answers
    /// what the first one did, and never merges twice.
    #[n(3)]
    pub operation: OperationId,
    #[n(4)]
    pub delete_branch: bool,
    /// The base branch it was shown with: refused when it was retargeted
    /// since. `None` from a peer before it.
    #[n(5)]
    #[cbor(default)]
    #[serde(default)]
    pub expected_base: Option<String>,
    /// An agent merges despite failed or running checks only with this,
    /// which it sets only when the user asked.
    #[n(6)]
    #[cbor(default)]
    #[serde(default)]
    pub despite_checks: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestCreate {
    #[n(0)]
    pub title: String,
    #[n(1)]
    pub body: String,
    /// The repository's default branch when `None`.
    #[n(2)]
    pub base: Option<String>,
    #[n(3)]
    pub draft: bool,
    /// Watch it right away.
    #[n(4)]
    pub watch: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub struct PullRequestUpdate {
    #[n(0)]
    pub title: Option<String>,
    #[n(1)]
    pub body: Option<String>,
    #[n(2)]
    pub base: Option<String>,
    /// `Some(false)` marks it ready for review, `Some(true)` a draft again.
    #[n(3)]
    pub draft: Option<bool>,
}

/// What the app or the thread's agent does with the thread's pull requests
/// ([`crate::AgentRequest::PullRequests`], [`crate::ThreadCall::PullRequest`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum PullRequestCall {
    /// The linked ones and how they stand; `refresh` reads them again
    /// unless they were read a moment ago. Answered with
    /// [`crate::AgentReply::PullRequests`].
    #[n(0)]
    Status {
        #[n(0)]
        refresh: bool,
    },
    /// Links one, after reading it. Answered with `PullRequests`.
    #[n(1)]
    Link {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        watch: bool,
    },
    /// Answered with `PullRequests`.
    #[n(2)]
    Unlink(#[n(0)] PullRequestRef),
    /// Turns waking the thread with its news on or off. Answered with
    /// `PullRequests`.
    #[n(3)]
    Watch {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        on: bool,
    },
    /// Merges a linked one. Answered with [`crate::AgentReply::Text`].
    #[n(4)]
    Merge(#[n(0)] PullRequestMerge),
    /// Pushes the thread's branch and opens a pull request for it, which is
    /// linked. Answered with `Text`.
    #[n(5)]
    Create(#[n(0)] PullRequestCreate),
    /// Pull requests of a repository: the one of the thread's folder when
    /// `None`. Answered with `Text`.
    #[n(6)]
    List {
        #[n(0)]
        repository: Option<String>,
        #[n(1)]
        filter: GitPullRequestFilter,
        #[n(2)]
        limit: u32,
    },
    /// How one stands, its review threads and comments and, with `diff`,
    /// its diff. Answered with `Text`.
    #[n(7)]
    Read {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        diff: bool,
    },
    /// The end of the logs of its failed checks, at most `bytes` per check.
    /// Answered with `Text`.
    #[n(8)]
    Logs {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        bytes: u32,
    },
    /// Runs its failed (GitHub Actions) checks again. Answered with `Text`.
    #[n(9)]
    Rerun(#[n(0)] PullRequestRef),
    /// Answered with `Text`.
    #[n(10)]
    Update {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        update: PullRequestUpdate,
    },
    /// Answered with `Text`.
    #[n(11)]
    Comment {
        #[n(0)]
        pr: PullRequestRef,
        #[n(1)]
        body: String,
    },
}

impl PullRequestCall {
    /// Whether it changes nothing on the forge or in the repository: such
    /// calls are fine in plan mode.
    #[must_use]
    pub fn reads(&self) -> bool {
        matches!(
            self,
            Self::Status { .. }
                | Self::List { .. }
                | Self::Read { .. }
                | Self::Logs { .. }
                | Self::Link { .. }
                | Self::Unlink(_)
                | Self::Watch { .. }
        )
    }

    pub fn validate(&self) -> Result<(), ErrorCode> {
        let body = |text: &str| {
            if text.len() > MAX_PULL_REQUEST_BODY || text.contains('\0') {
                Err(ErrorCode::BadRequest)
            } else {
                Ok(())
            }
        };
        let line = |text: &str| {
            if text.trim().is_empty()
                || text.len() > MAX_PULL_REQUEST_TEXT
                || text.chars().any(char::is_control)
            {
                Err(ErrorCode::BadRequest)
            } else {
                Ok(())
            }
        };
        let branch = |text: &str| {
            line(text)?;
            if text.starts_with('-') {
                return Err(ErrorCode::BadRequest);
            }
            Ok(())
        };
        match self {
            Self::Status { .. } => Ok(()),
            Self::Link { pr, .. }
            | Self::Unlink(pr)
            | Self::Watch { pr, .. }
            | Self::Read { pr, .. }
            | Self::Logs { pr, .. }
            | Self::Rerun(pr) => pr.validate(),
            Self::Merge(merge) => {
                merge.pr.validate()?;
                merge.expected_base.as_deref().map_or(Ok(()), branch)?;
                if is_commit(&merge.expected_head) {
                    Ok(())
                } else {
                    Err(ErrorCode::BadRequest)
                }
            }
            Self::Create(create) => {
                line(&create.title)?;
                body(&create.body)?;
                create.base.as_deref().map_or(Ok(()), branch)
            }
            Self::List {
                repository, limit, ..
            } => {
                if *limit == 0 || *limit > 100 {
                    return Err(ErrorCode::BadRequest);
                }
                match repository {
                    Some(repository) if !is_repository(repository) => Err(ErrorCode::BadRequest),
                    _ => Ok(()),
                }
            }
            Self::Update { pr, update } => {
                pr.validate()?;
                update.title.as_deref().map_or(Ok(()), line)?;
                update.body.as_deref().map_or(Ok(()), body)?;
                update.base.as_deref().map_or(Ok(()), branch)
            }
            Self::Comment { pr, body: text } => {
                pr.validate()?;
                body(text)?;
                if text.trim().is_empty() {
                    return Err(ErrorCode::BadRequest);
                }
                Ok(())
            }
        }
    }
}

/// What a [`crate::AgentReply::PullRequests`] may carry.
pub(crate) fn validate_thread_pull_requests(reply: &ThreadPullRequests) -> Result<(), ErrorCode> {
    if reply.pull_requests.len() > MAX_THREAD_PULL_REQUESTS
        || reply.detail.len() > MAX_PULL_REQUEST_TEXT
    {
        return Err(ErrorCode::BadRequest);
    }
    for entry in &reply.pull_requests {
        entry.linked.pr.validate()?;
        if let Some(status) = &entry.status {
            status.validate()?;
        }
    }
    Ok(())
}

/// What a [`crate::ThreadEvent::PullRequests`] may carry.
pub(crate) fn validate_event(event: &PullRequestsEvent) -> Result<(), ErrorCode> {
    if event.linked.len() > MAX_THREAD_PULL_REQUESTS {
        return Err(ErrorCode::BadRequest);
    }
    event
        .linked
        .iter()
        .try_for_each(|linked| linked.pr.validate())
}

impl PullRequestStatus {
    fn validate(&self) -> Result<(), ErrorCode> {
        let texts = [
            &self.title,
            &self.head_branch,
            &self.head_oid,
            &self.base_branch,
            &self.head_repository,
        ];
        if texts.iter().any(|text| text.len() > MAX_PULL_REQUEST_TEXT)
            || self.checks.len() > MAX_PULL_REQUEST_CHECKS
            || self.merge_methods.len() > 3
            || self.checks.iter().any(|check| {
                check.name.len() > MAX_PULL_REQUEST_TEXT
                    || check.url.as_ref().is_some_and(|url| {
                        url.len() > crate::MAX_LINK_URL || !url.starts_with("https://")
                    })
            })
        {
            return Err(ErrorCode::BadRequest);
        }
        Ok(())
    }
}

/// Samples of every message about pull requests, for the fixtures.
#[allow(clippy::too_many_lines, reason = "One sample after the other")]
pub(crate) fn samples(session: crate::SessionId) -> Vec<crate::Message> {
    use crate::{
        AgentReply, AgentRequest, Message, PromptFrom, PromptOrigin, PromptSource, ReplyBody,
        RequestBody, RequestId, ThreadCall, ThreadEvent, ThreadRecord,
    };
    let pr = PullRequestRef {
        repository: "github.com/acme/atur".to_owned(),
        number: 12,
    };
    let head = "4f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39".to_owned();
    let request = |id: u32, call: PullRequestCall| Message::Request {
        id: RequestId(id),
        body: RequestBody::Agent(AgentRequest::PullRequests { session, call }),
    };
    let agent = |id: u32, call: PullRequestCall| Message::Request {
        id: RequestId(id),
        body: RequestBody::Agent(AgentRequest::AsThread {
            thread: session,
            call: ThreadCall::PullRequest(call),
        }),
    };
    let linked = LinkedPullRequest {
        pr: pr.clone(),
        source: PullRequestSource::Created,
        watch: true,
    };
    vec![
        request(60, PullRequestCall::Status { refresh: true }),
        request(
            61,
            PullRequestCall::Link {
                pr: pr.clone(),
                watch: false,
            },
        ),
        request(62, PullRequestCall::Unlink(pr.clone())),
        request(
            63,
            PullRequestCall::Watch {
                pr: pr.clone(),
                on: true,
            },
        ),
        request(
            64,
            PullRequestCall::Merge(PullRequestMerge {
                pr: pr.clone(),
                method: GitMergeMethod::Squash,
                expected_head: head.clone(),
                operation: OperationId::from_u128(64),
                delete_branch: false,
                expected_base: Some("main".to_owned()),
                despite_checks: false,
            }),
        ),
        agent(
            65,
            PullRequestCall::Create(PullRequestCreate {
                title: "Fix the flaky test".to_owned(),
                body: "Waits for the port.".to_owned(),
                base: Some("main".to_owned()),
                draft: true,
                watch: true,
            }),
        ),
        agent(
            66,
            PullRequestCall::Logs {
                pr: pr.clone(),
                bytes: 8192,
            },
        ),
        Message::Reply {
            id: RequestId(60),
            body: ReplyBody::Agent(AgentReply::PullRequests(Box::new(ThreadPullRequests {
                pull_requests: vec![ThreadPullRequest {
                    linked: linked.clone(),
                    status: Some(PullRequestStatus {
                        title: "Fix the flaky test".to_owned(),
                        state: PullRequestState::Open,
                        head_branch: "atur-flaky-test".to_owned(),
                        head_oid: head,
                        base_branch: "main".to_owned(),
                        head_repository: "acme/atur".to_owned(),
                        checks: vec![PullRequestCheck {
                            name: "test".to_owned(),
                            state: CheckState::Failed,
                            url: Some(
                                "https://github.com/acme/atur/actions/runs/1/job/2".to_owned(),
                            ),
                        }],
                        review: ReviewDecision::ChangesRequested,
                        unresolved: 2,
                        mergeable: Some(false),
                        merge_methods: vec![GitMergeMethod::Squash, GitMergeMethod::Merge],
                        fetched: 1_796_000_002_000,
                    }),
                }],
                problem: Some(PullRequestProblem::RateLimited),
                detail: "API rate limit exceeded".to_owned(),
                again: 300,
            }))),
        },
        Message::Reply {
            id: RequestId(64),
            body: ReplyBody::Agent(AgentReply::Text(
                "Merged acme/atur#12 by squash.".to_owned(),
            )),
        },
        Message::ThreadRecords(vec![
            ThreadRecord {
                seq: 70,
                time: 1_796_000_002_100,
                event: ThreadEvent::PullRequests(PullRequestsEvent {
                    linked: vec![linked],
                }),
            },
            ThreadRecord {
                seq: 71,
                time: 1_796_000_002_200,
                event: ThreadEvent::Prompt(crate::PromptEvent {
                    text: "Checks failed: test".to_owned(),
                    images: Vec::new(),
                    steer: false,
                    from: Some(PromptFrom {
                        origin: PromptOrigin::PullRequest,
                        threads: vec![PromptSource {
                            session,
                            title: pr.short(),
                            report: 0,
                        }],
                    }),
                }),
            },
        ]),
    ]
}
