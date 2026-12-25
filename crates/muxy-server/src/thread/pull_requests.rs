//! The pull requests a thread links to, kept in its `meta.json`, and what a
//! watch has told it of them: news is told once, also across restarts.

use muxy_protocol::{
    CheckState, LinkedPullRequest, PullRequestRef, PullRequestSource, PullRequestState,
};
use serde::{Deserialize, Serialize};

use crate::git::pulls::{Counts, Fetched, Said, short_oid};

/// The most pieces of news kept for a thread that doesn't take them.
const MAX_NEWS: usize = 20;
const DROPPED: &str =
    "(Older news was dropped while the thread was held; pull_request_read shows how they stand.)";

/// What a thread keeps of its pull requests.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Pulls {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) linked: Vec<PullLink>,
    /// News a watch found that the thread hasn't been told yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) news: Vec<String>,
    /// Pull requests unlinked by hand (`host/owner/name#number`), which the
    /// thread's branch doesn't link again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unlinked: Vec<String>,
}

impl Pulls {
    pub(crate) fn is_empty(&self) -> bool {
        self.linked.is_empty() && self.news.is_empty() && self.unlinked.is_empty()
    }

    /// Whether the watch has something to do here.
    pub(crate) fn watched(&self) -> bool {
        !self.news.is_empty() || self.linked.iter().any(|link| link.watch)
    }

    pub(crate) fn find(&self, pr: &PullRequestRef) -> Option<&PullLink> {
        self.linked.iter().find(|link| link.is(pr))
    }

    pub(crate) fn find_mut(&mut self, pr: &PullRequestRef) -> Option<&mut PullLink> {
        self.linked.iter_mut().find(|link| link.is(pr))
    }

    /// Adds a pull request's news; a thread held for a long time keeps
    /// only the latest [`MAX_NEWS`].
    pub(crate) fn push_news(&mut self, news: String) {
        if self.news.len() >= MAX_NEWS {
            self.news.remove(0);
            if !self.news[0].starts_with(DROPPED) {
                self.news.insert(0, DROPPED.to_owned());
            }
            if self.news.len() > MAX_NEWS {
                self.news.remove(1);
            }
        }
        self.news.push(news);
    }

    /// What lists of threads show: the latest linked one that was read.
    pub(crate) fn badge(&self) -> Option<muxy_protocol::PullRequestBadge> {
        self.linked.iter().rev().find_map(|link| link.badge)
    }

    /// As the protocol has them.
    pub(crate) fn listed(&self) -> Vec<LinkedPullRequest> {
        self.linked.iter().map(PullLink::listed).collect()
    }
}

/// One linked pull request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PullLink {
    /// `host/owner/name`.
    pub(crate) repository: String,
    pub(crate) number: u64,
    #[serde(default)]
    pub(crate) source: Source,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) watch: bool,
    /// What the watch has told the thread of; set when the watch begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) seen: Option<Seen>,
    /// How it stood when last read, for lists of threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) badge: Option<muxy_protocol::PullRequestBadge>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    #[default]
    Linked,
    Created,
    Branch,
}

impl PullLink {
    pub(crate) fn new(pr: &PullRequestRef, source: PullRequestSource) -> Self {
        Self {
            repository: pr.repository.clone(),
            number: pr.number,
            source: match source {
                PullRequestSource::Created => Source::Created,
                PullRequestSource::Branch => Source::Branch,
                _ => Source::Linked,
            },
            watch: false,
            seen: None,
            badge: None,
        }
    }

    pub(crate) fn pr(&self) -> PullRequestRef {
        PullRequestRef {
            repository: self.repository.clone(),
            number: self.number,
        }
    }

    pub(crate) fn is(&self, pr: &PullRequestRef) -> bool {
        self.number == pr.number && self.repository.eq_ignore_ascii_case(&pr.repository)
    }

    fn listed(&self) -> LinkedPullRequest {
        LinkedPullRequest {
            pr: self.pr(),
            source: match self.source {
                Source::Linked => PullRequestSource::Linked,
                Source::Created => PullRequestSource::Created,
                Source::Branch => PullRequestSource::Branch,
            },
            watch: self.watch,
        }
    }
}

/// What a watch has told of one pull request.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Seen {
    pub(crate) state: String,
    pub(crate) head: String,
    /// Checks of `head` whose failure was told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed: Vec<String>,
    /// That all checks of `head` passed was told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) passed: bool,
    #[serde(default)]
    pub(crate) reviews: u32,
    #[serde(default)]
    pub(crate) comments: u32,
    #[serde(default)]
    pub(crate) threads: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) conflict: bool,
}

fn state_key(state: PullRequestState) -> &'static str {
    match state {
        PullRequestState::Open => "open",
        PullRequestState::Draft => "draft",
        PullRequestState::Merged => "merged",
        PullRequestState::Closed => "closed",
        PullRequestState::Unrecognized(_) => "unknown",
    }
}

impl Seen {
    /// How it stands now, as if all of it had been told: where a watch
    /// begins.
    pub(crate) fn of(fetched: &Fetched) -> Self {
        news(&Self::baseline(fetched), fetched).0
    }

    fn baseline(fetched: &Fetched) -> Self {
        let status = &fetched.status;
        let (pending, _, failed) = status.check_counts();
        Self {
            state: state_key(status.state).to_owned(),
            head: status.head_oid.clone(),
            failed: Vec::new(),
            passed: false,
            reviews: fetched.counts.reviews,
            comments: fetched.counts.comments,
            threads: fetched.counts.threads,
            conflict: status.mergeable == Some(false),
        }
        .with_checks(pending == 0 && failed == 0 && !status.checks.is_empty())
    }

    fn with_checks(mut self, passed: bool) -> Self {
        self.passed = passed;
        self
    }
}

/// What changed since `seen`, as lines for the agent, and what is told then.
/// Comment texts are not in them: the agent reads those with
/// `pull_request_read`.
pub(crate) fn news(seen: &Seen, now: &Fetched) -> (Seen, Vec<String>) {
    let status = &now.status;
    let mut told = seen.clone();
    let mut lines = Vec::new();
    if !told.head.eq_ignore_ascii_case(&status.head_oid) {
        told.head.clone_from(&status.head_oid);
        told.failed.clear();
        told.passed = false;
    }
    checks_news(&mut told, &mut lines, now);
    reviews_news(&mut told, &mut lines, &now.counts);
    // Only what GitHub worked out: an unknown state is no change.
    if let Some(mergeable) = status.mergeable {
        if !mergeable && !told.conflict {
            lines.push(format!(
                "It conflicts with {} now.",
                name(&status.base_branch)
            ));
        }
        told.conflict = !mergeable;
    }
    let state = state_key(status.state);
    if state != told.state {
        match status.state {
            PullRequestState::Merged => lines.push("It was merged.".to_owned()),
            PullRequestState::Closed => lines.push("It was closed without merging.".to_owned()),
            PullRequestState::Open if told.state == "draft" => {
                lines.push("It is ready for review now.".to_owned());
            }
            PullRequestState::Open => lines.push("It was reopened.".to_owned()),
            _ => {}
        }
        state.clone_into(&mut told.state);
    }
    (told, lines)
}

/// A name from GitHub (a check, a branch, a login) on one line, quoted, cut
/// to 100 bytes.
pub(crate) fn name(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "\"{}\"",
        crate::git::pulls::cut(&line, 100).replace('"', "'")
    )
}

/// Failed checks (each once per head) and all checks passed (once per
/// head). With more checks than were listed, GitHub's sum decides.
fn checks_news(told: &mut Seen, lines: &mut Vec<String>, now: &Fetched) {
    let status = &now.status;
    let failed: Vec<&str> = status
        .checks
        .iter()
        .filter(|check| check.state == CheckState::Failed)
        .map(|check| check.name.as_str())
        .collect();
    let new: Vec<&str> = failed
        .iter()
        .copied()
        .filter(|failed| !told.failed.iter().any(|told| told == failed))
        .collect();
    let rollup = now.rollup.as_deref();
    if !new.is_empty() {
        lines.push(format!(
            "Checks failed at {}: {} ({} of {} listed checks failed). ci_logs shows their logs.",
            short_oid(&status.head_oid),
            new.iter()
                .map(|failed| name(failed))
                .collect::<Vec<_>>()
                .join(", "),
            failed.len(),
            status.checks.len()
        ));
        told.failed
            .extend(new.iter().map(|failed| (*failed).to_owned()));
    } else if now.more_checks
        && matches!(rollup, Some("FAILURE" | "ERROR"))
        && told.failed.is_empty()
    {
        lines.push(format!(
            "Checks failed at {}, among more than GitHub lists here; see them on GitHub.",
            short_oid(&status.head_oid)
        ));
        told.failed.push(String::new());
    }
    let (pending, passed, _) = status.check_counts();
    let all_passed = if now.more_checks {
        rollup == Some("SUCCESS")
    } else {
        pending == 0 && failed.is_empty() && !status.checks.is_empty()
    };
    if all_passed && !told.passed {
        lines.push(format!(
            "All checks passed at {} ({passed} listed).",
            short_oid(&status.head_oid)
        ));
        told.passed = true;
    }
}

/// New reviews, review threads and comments: only those of people with
/// write access, installed apps and the signed-in user are news; the rest
/// count as told.
fn reviews_news(told: &mut Seen, lines: &mut Vec<String>, counts: &Counts) {
    let newest = |total: u32, before: u32, recent: &[Said]| -> Vec<Said> {
        let new = usize::try_from(total.saturating_sub(before)).unwrap_or(usize::MAX);
        let start = recent.len().saturating_sub(new);
        recent[start..]
            .iter()
            .filter(|said| said.trusted)
            .cloned()
            .collect()
    };
    let reviews = newest(counts.reviews, told.reviews, &counts.recent_reviews);
    if let Some(latest) = reviews.last() {
        lines.push(format!(
            "{} new review(s), the latest by {}: {}.",
            reviews.len(),
            name(&latest.login),
            latest.what
        ));
    }
    told.reviews = counts.reviews;
    let threads = newest(counts.threads, told.threads, &counts.recent_threads);
    if let Some(latest) = threads.last() {
        lines.push(format!(
            "{} new review thread(s) on the code, the latest by {}.",
            threads.len(),
            name(&latest.login)
        ));
    }
    told.threads = counts.threads;
    let comments = newest(counts.comments, told.comments, &counts.recent_comments);
    if let Some(latest) = comments.last() {
        lines.push(format!(
            "{} new comment(s), the latest by {}.",
            comments.len(),
            name(&latest.login)
        ));
    }
    told.comments = counts.comments;
}

/// Whether a watch is over: the pull request was merged or closed.
pub(crate) fn finished(fetched: &Fetched) -> bool {
    matches!(
        fetched.status.state,
        PullRequestState::Merged | PullRequestState::Closed
    )
}

/// The news lines of one pull request, headed by it.
pub(crate) fn headed(pr: &PullRequestRef, title: &str, lines: &[String]) -> String {
    format!(
        "{} {}:\n{}",
        pr.short(),
        name(title),
        lines
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use muxy_protocol::{PullRequestCheck, PullRequestStatus, ReviewDecision};

    fn fetched(head: &str, checks: &[CheckState], state: PullRequestState) -> Fetched {
        Fetched {
            url: "https://github.com/acme/atur/pull/1".to_owned(),
            status: PullRequestStatus {
                title: "T".to_owned(),
                state,
                head_branch: "b".to_owned(),
                head_oid: head.to_owned(),
                base_branch: "main".to_owned(),
                head_repository: "acme/atur".to_owned(),
                checks: checks
                    .iter()
                    .enumerate()
                    .map(|(index, state)| PullRequestCheck {
                        name: format!("check{index}"),
                        state: *state,
                        url: None,
                    })
                    .collect(),
                review: ReviewDecision::None,
                unresolved: 0,
                mergeable: Some(true),
                merge_methods: Vec::new(),
                fetched: 0,
            },
            counts: Counts::default(),
            failed_jobs: Vec::new(),
            rollup: None,
            more_checks: false,
            default_branch: Some("main".to_owned()),
        }
    }

    fn by(login: &str, trusted: bool) -> Said {
        Said {
            login: login.to_owned(),
            trusted,
            what: "commented".to_owned(),
        }
    }

    #[test]
    fn each_piece_of_news_is_told_once_and_a_new_head_starts_over() {
        use CheckState::{Failed, Passed, Pending};
        let open = PullRequestState::Open;
        let seen = Seen::of(&fetched("a", &[Pending, Pending], open));
        let (seen, lines) = news(&seen, &fetched("a", &[Failed, Pending], open));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("check0"));
        // The same failure, and the other check passing, is nothing new.
        let (seen, lines) = news(&seen, &fetched("a", &[Failed, Passed], open));
        assert!(lines.is_empty(), "{lines:?}");
        // A push: the same check failing again is news.
        let (seen, lines) = news(&seen, &fetched("b", &[Failed, Pending], open));
        assert_eq!(lines.len(), 1, "{lines:?}");
        let (seen, lines) = news(&seen, &fetched("c", &[Passed, Passed], open));
        assert_eq!(lines, vec!["All checks passed at c (2 listed).".to_owned()]);
        let (seen, lines) = news(&seen, &fetched("c", &[Passed, Passed], open));
        assert!(lines.is_empty());
        let mut merged = fetched("c", &[Passed, Passed], PullRequestState::Merged);
        merged.counts.comments = 2;
        merged.counts.recent_comments = vec![by("octo", true), by("stranger", false)];
        let (seen, lines) = news(&seen, &merged);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(news(&seen, &merged).1.is_empty());
        // What the watch began with is never news.
        assert!(news(&Seen::of(&merged), &merged).1.is_empty());
    }

    /// Anyone may comment on a public pull request: only people with write
    /// access, installed apps and the user wake the thread.
    #[test]
    fn only_people_with_write_access_wake_a_thread() {
        let open = PullRequestState::Open;
        let start = fetched("a", &[], open);
        let seen = Seen::of(&start);
        let mut now = start.clone();
        now.counts.comments = 2;
        now.counts.reviews = 1;
        now.counts.recent_comments = vec![by("spammer", false), by("drive-by", false)];
        now.counts.recent_reviews = vec![by("stranger", false)];
        let (seen, lines) = news(&seen, &now);
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!((seen.comments, seen.reviews), (2, 1));
        now.counts.comments = 4;
        now.counts
            .recent_comments
            .extend([by("maintainer", true), by("spammer", false)]);
        let (_, lines) = news(&seen, &now);
        assert_eq!(
            lines,
            vec!["1 new comment(s), the latest by \"maintainer\".".to_owned()]
        );
    }

    /// While GitHub works out whether it merges cleanly, nothing changed.
    #[test]
    fn a_conflict_is_told_once_however_often_github_is_unsure() {
        let mut now = fetched("a", &[], PullRequestState::Open);
        let mut seen = Seen::of(&now);
        let mut told = 0;
        for mergeable in [Some(false), None, Some(false), None, Some(false)] {
            now.status.mergeable = mergeable;
            let (next, lines) = news(&seen, &now);
            told += lines.len();
            seen = next;
        }
        assert_eq!(told, 1);
    }
}
