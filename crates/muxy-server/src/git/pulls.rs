//! Pull requests of agent threads, through the GitHub CLI of the server's
//! computer: how they stand (one GraphQL request per repository for any
//! number of them), merging, creating, and what an agent reads and changes.
//! Every call names the pull request's repository; none resolves it from a
//! folder, so a fork and its upstream can't be mixed up.

use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use muxy_protocol::{
    CheckState, ErrorCode, GitMergeMethod, GitPullRequestAction, GitReply, MAX_PULL_REQUEST_TEXT,
    OperationId, PullRequestCheck, PullRequestMerge, PullRequestProblem, PullRequestRef,
    PullRequestState, PullRequestStatus, ReviewDecision,
};
use serde_json::Value;

use super::{Git, command};
use crate::ServerError;

/// How long one `gh` may take.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most a `gh` prints that is read whole.
const OUTPUT: usize = 8 * 1024 * 1024;
/// Merges remembered by their operation, for retries.
const REMEMBERED: usize = 64;
/// The most checks read per pull request.
const CHECKS: usize = 100;

/// Why `gh` couldn't answer, and for how long that should hold calls back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    pub(crate) problem: PullRequestProblem,
    pub(crate) detail: String,
}

impl Failure {
    fn failed(detail: impl Into<String>) -> Self {
        Self {
            problem: PullRequestProblem::Failed,
            detail: detail.into(),
        }
    }

    pub(crate) fn error(&self) -> ServerError {
        let text = match self.problem {
            PullRequestProblem::NoCli => {
                "The GitHub CLI (gh) is not installed on the server's computer.".to_owned()
            }
            PullRequestProblem::SignedOut => {
                "The GitHub CLI is not signed in: run `gh auth login` on the server's computer."
                    .to_owned()
            }
            PullRequestProblem::Offline => format!("GitHub can't be reached: {}", self.detail),
            PullRequestProblem::RateLimited => {
                format!("GitHub's rate limit is used up for now: {}", self.detail)
            }
            _ => format!("GitHub CLI: {}", self.detail),
        };
        ServerError::new(ErrorCode::BadRequest, text)
    }
}

/// What a `gh` printed.
struct Ran {
    stdout: Vec<u8>,
    stderr: String,
    success: bool,
    /// Only the end of the output was kept.
    cut: bool,
}

/// How a pull request stands, with what a watch compares.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Fetched {
    pub(crate) url: String,
    pub(crate) status: PullRequestStatus,
    pub(crate) counts: Counts,
    /// Failed GitHub Actions checks: the job's and the run's IDs.
    pub(crate) failed_jobs: Vec<(String, u64, Option<u64>)>,
    /// GitHub's sum of all checks (`SUCCESS`, `FAILURE`, `PENDING`, …).
    pub(crate) rollup: Option<String>,
    /// There are more checks than `status.checks` lists.
    pub(crate) more_checks: bool,
    /// The repository's default branch.
    pub(crate) default_branch: Option<String>,
}

/// What reviewers and commenters did, counted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Counts {
    pub(crate) reviews: u32,
    pub(crate) comments: u32,
    pub(crate) threads: u32,
    /// The latest reviews, comments and review threads (their first
    /// comment), oldest first: up to 20, 20 and 100.
    pub(crate) recent_reviews: Vec<Said>,
    pub(crate) recent_comments: Vec<Said>,
    pub(crate) recent_threads: Vec<Said>,
}

/// Who said something, and what a review said.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Said {
    pub(crate) login: String,
    /// The repository's owner, a member or a collaborator, an app installed
    /// on it, or the signed-in user: someone whose word may wake a thread.
    pub(crate) trusted: bool,
    /// A review's state, such as `approved`.
    pub(crate) what: String,
}

/// Merges under way and done, so a double click or a retried request never
/// merges twice or something else.
#[derive(Debug, Default)]
pub(crate) struct Merges {
    running: Mutex<HashSet<PullRequestRef>>,
    done: Mutex<VecDeque<(OperationId, PullRequestRef, String)>>,
    /// A stand-in `gh` for tests that hold the registry shared.
    #[cfg(test)]
    pub(crate) cli: Mutex<Option<std::path::PathBuf>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `text` cut to `most` bytes at a character boundary.
pub(crate) fn cut(text: &str, most: usize) -> String {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn bad(message: impl Into<String>) -> ServerError {
    ServerError::new(ErrorCode::BadRequest, message)
}

/// The parts of `host/owner/name`.
fn parts(repository: &str) -> (&str, &str, &str) {
    let mut parts = repository.splitn(3, '/');
    let host = parts.next().unwrap_or_default();
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    (host, owner, name)
}

impl Git {
    /// Runs this `gh` for pull requests from now on.
    #[cfg(test)]
    pub(crate) fn use_github_cli(&self, path: std::path::PathBuf) {
        *lock(&self.github.cli) = Some(path.clone());
        *lock(&self.merges.cli) = Some(path);
    }

    fn gh_command(&self, folder: &Path, args: &[&str]) -> Command {
        let executable = self.github.executable.clone();
        #[cfg(test)]
        let executable = lock(&self.merges.cli).clone().or(executable);
        let executable = executable
            .or_else(command::github_cli)
            .unwrap_or_else(|| "gh".into());
        let mut command = Command::new(executable);
        command
            .args(args)
            .current_dir(folder)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("GH_REPO")
            .env_remove("GH_HOST")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("LC_ALL", "C")
            .env("NO_COLOR", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .process_group(0);
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("GIT_")
                && !matches!(
                    key.as_ref(),
                    "GIT_SSH" | "GIT_SSH_COMMAND" | "GIT_SSH_VARIANT" | "GIT_ASKPASS"
                )
            {
                command.env_remove(name);
            }
        }
        command.env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    /// Runs `gh` in `folder`; with `tail`, keeps only the last that many
    /// bytes of what it prints, however much that is.
    fn gh(&self, folder: &Path, args: &[&str], tail: Option<usize>) -> Result<Ran, Failure> {
        let mut child = self.gh_command(folder, args).spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Failure {
                    problem: PullRequestProblem::NoCli,
                    detail: "gh is not installed".to_owned(),
                }
            } else {
                Failure::failed(format!("gh could not start: {error}"))
            }
        })?;
        let id = child.id();
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(Failure::failed("gh has no output"));
        };
        let errors = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut bytes);
            // Drain the rest so gh never blocks on it.
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            bytes
        });
        let output = std::thread::spawn(move || {
            let mut kept: VecDeque<u8> = VecDeque::new();
            let mut buffer = vec![0; 64 * 1024];
            let mut cut = false;
            let most = tail.unwrap_or(OUTPUT);
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        kept.extend(&buffer[..n]);
                        if kept.len() > most {
                            if tail.is_none() {
                                // Too much to be what was asked: stop reading.
                                return (Vec::from(kept), true);
                            }
                            kept.drain(..kept.len() - most);
                            cut = true;
                        }
                    }
                }
            }
            (Vec::from(kept), cut)
        });
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => break None,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break None,
            }
        };
        let Some(status) = status else {
            kill_group(id);
            let _ = child.wait();
            return Err(Failure {
                problem: PullRequestProblem::Offline,
                detail: "gh took too long".to_owned(),
            });
        };
        let (stdout, cut) = output.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&errors.join().unwrap_or_default())
            .trim()
            .to_owned();
        if cut && tail.is_none() {
            return Err(Failure::failed("gh printed more than expected"));
        }
        let ran = Ran {
            stdout,
            stderr,
            success: status.success(),
            cut,
        };
        if !ran.success
            && let Some(failure) = classify(&ran.stderr)
        {
            return Err(failure);
        }
        Ok(ran)
    }

    /// Runs `gh` and fails unless it succeeded.
    fn gh_ok(&self, folder: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let ran = self.gh(folder, args, None)?;
        if ran.success {
            Ok(ran.stdout)
        } else if ran.stderr.is_empty() {
            Err(Failure::failed("gh failed"))
        } else {
            Err(Failure::failed(cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)))
        }
    }

    /// Runs a GraphQL query against the repository's host. GitHub answers
    /// what it could next to the errors of what it couldn't (a pull request
    /// that doesn't exist), so the data is read whenever there is some.
    fn graphql(
        &self,
        repository: &str,
        query: &str,
        variables: &[(&str, &str)],
    ) -> Result<(Value, Vec<String>), Failure> {
        let (host, _, _) = parts(repository);
        let query = format!("query={query}");
        let mut args = vec!["api", "--hostname", host, "graphql", "-f", &query];
        let variables: Vec<String> = variables
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        for variable in &variables {
            args.extend(["-f", variable]);
        }
        let ran = self.gh(&std::env::temp_dir(), &args, None)?;
        let value: Value = serde_json::from_slice(&ran.stdout).map_err(|_| {
            Failure::failed(if ran.stderr.is_empty() {
                "GitHub's answer can't be read".to_owned()
            } else {
                cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)
            })
        })?;
        let errors: Vec<String> = value["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|error| {
                let kind = error["type"].as_str().unwrap_or_default();
                let message = error["message"].as_str().unwrap_or_default();
                format!("{kind}: {message}")
            })
            .collect();
        if let Some(failure) = errors.iter().find_map(|error| classify(error)) {
            return Err(failure);
        }
        if value["data"].is_null() {
            return Err(Failure::failed(
                errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)),
            ));
        }
        Ok((value, errors))
    }

    /// How these pull requests of one repository stand, in one request:
    /// `None` for one GitHub doesn't know.
    pub(crate) fn pull_request_statuses(
        &self,
        repository: &str,
        numbers: &[u64],
    ) -> Result<Vec<Option<Fetched>>, Failure> {
        if numbers.is_empty() {
            return Ok(Vec::new());
        }
        let (_, owner, name) = parts(repository);
        let mut fields = String::new();
        for number in numbers {
            let _ = write!(
                fields,
                "p{number}: pullRequest(number: {number}) {{ ...F }} "
            );
        }
        let query = format!(
            "query($owner: String!, $name: String!) {{ viewer {{ login }} repository(owner: $owner, name: $name) {{ mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed defaultBranchRef {{ name }} {fields}}} }} {STATUS_FRAGMENT}"
        );
        let (value, errors) =
            self.graphql(repository, &query, &[("owner", owner), ("name", name)])?;
        let found = &value["data"]["repository"];
        if found.is_null() {
            return Err(Failure::failed(errors.first().cloned().unwrap_or_else(
                || format!("No repository {owner}/{name}, or no access to it"),
            )));
        }
        let methods = merge_methods(found);
        let fetched = now_ms();
        let context = Context {
            merge_methods: methods,
            default_branch: found["defaultBranchRef"]["name"]
                .as_str()
                .map(str::to_owned),
            viewer: value["data"]["viewer"]["login"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            fetched,
        };
        Ok(numbers
            .iter()
            .map(|number| {
                parse_status(&found[format!("p{number}")], &context).filter(|status| {
                    // Answered for the repository asked, not one it
                    // was moved to.
                    PullRequestRef::from_url(&status.url).is_some_and(|found| {
                        found.number == *number && found.repository.eq_ignore_ascii_case(repository)
                    })
                })
            })
            .collect())
    }

    /// One pull request, read now.
    pub(crate) fn pull_request_status(&self, pr: &PullRequestRef) -> Result<Fetched, ServerError> {
        self.pull_request_statuses(&pr.repository, &[pr.number])
            .map_err(|failure| failure.error())?
            .pop()
            .flatten()
            .ok_or_else(|| bad(format!("GitHub has no pull request {}", pr.short())))
    }

    /// Merges `merge.pr` only at the head and base it names, only once per
    /// operation, and never two at once. An agent's merge also waits for
    /// the checks unless it says the user wants it anyway. Answers what
    /// happened, for the one who asked.
    pub(crate) fn merge_pull_request(
        &self,
        merge: &PullRequestMerge,
        agent: bool,
    ) -> Result<String, ServerError> {
        let pr = PullRequestRef {
            repository: merge.pr.repository.to_ascii_lowercase(),
            number: merge.pr.number,
        };
        if let Some((_, _, done)) = lock(&self.merges.done)
            .iter()
            .find(|(operation, merged, _)| *operation == merge.operation && *merged == pr)
        {
            return Ok(done.clone());
        }
        if !lock(&self.merges.running).insert(pr.clone()) {
            return Err(bad(format!(
                "A merge of {} is already under way; nothing more was done.",
                pr.short()
            )));
        }
        let result = self.merge_once(merge, agent);
        lock(&self.merges.running).remove(&pr);
        // Only what merged is answered again: after a failure, asking again
        // tries again, as safely as the first time.
        if let Ok(text) = &result {
            let mut done = lock(&self.merges.done);
            if done.len() >= REMEMBERED {
                done.pop_front();
            }
            done.push_back((merge.operation, pr, text.clone()));
        }
        result
    }

    #[allow(clippy::too_many_lines, reason = "Each step that keeps a merge right")]
    fn merge_once(&self, merge: &PullRequestMerge, agent: bool) -> Result<String, ServerError> {
        let pr = &merge.pr;
        let short = pr.short();
        let head = merge.expected_head.to_ascii_lowercase();
        let before = self.pull_request_status(pr)?;
        let at = |fetched: &Fetched| fetched.status.head_oid.eq_ignore_ascii_case(&head);
        match before.status.state {
            PullRequestState::Merged if at(&before) => {
                return Ok(format!(
                    "{short} is merged already, at {}.",
                    short_oid(&head)
                ));
            }
            PullRequestState::Merged => {
                return Err(bad(format!(
                    "{short} was merged already, at {} rather than {}. Nothing was done.",
                    short_oid(&before.status.head_oid),
                    short_oid(&head)
                )));
            }
            PullRequestState::Open => {}
            PullRequestState::Draft => {
                return Err(bad(format!(
                    "{short} is a draft; mark it ready for review first. Nothing was merged."
                )));
            }
            _ => {
                return Err(bad(format!("{short} is closed. Nothing was merged.")));
            }
        }
        if !at(&before) {
            return Err(bad(format!(
                "{short} moved: its head is {} now, not {}. Read it again before merging. Nothing was merged.",
                short_oid(&before.status.head_oid),
                short_oid(&head)
            )));
        }
        if let Some(base) = &merge.expected_base
            && *base != before.status.base_branch
        {
            return Err(bad(format!(
                "{short} was retargeted: it now merges into {}, not {base}. Read it again before merging. Nothing was merged.",
                one_line(&before.status.base_branch)
            )));
        }
        if !before.status.merge_methods.contains(&merge.method) {
            return Err(bad(format!(
                "{} doesn't allow merging by {}. Nothing was merged.",
                pr.repository,
                method_name(merge.method)
            )));
        }
        let (pending, _, failed) = before.status.check_counts();
        let (pending, failed) = match before.rollup.as_deref() {
            // More checks than were listed: GitHub's sum of all of them.
            Some("FAILURE" | "ERROR") if before.more_checks => (pending, failed.max(1)),
            Some("PENDING" | "EXPECTED") if before.more_checks => (pending.max(1), failed),
            _ => (pending, failed),
        };
        if agent && !merge.despite_checks && (failed > 0 || pending > 0) {
            return Err(bad(format!(
                "{short} has {failed} failed and {pending} running check(s). Nothing was merged. Wait for them, or merge with despite_checks only if the user asked you to merge anyway."
            )));
        }
        let number = pr.number.to_string();
        let flag = match merge.method {
            GitMergeMethod::Merge => "--merge",
            GitMergeMethod::Squash => "--squash",
            GitMergeMethod::Rebase => "--rebase",
        };
        // Outside any checkout, so gh touches no local branch.
        let args = [
            "pr",
            "merge",
            number.as_str(),
            "--repo",
            pr.repository.as_str(),
            flag,
            "--match-head-commit",
            head.as_str(),
        ];
        let merged = self.gh(&std::env::temp_dir(), &args, None).and_then(|ran| {
            if ran.success {
                Ok(format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&ran.stdout),
                    ran.stderr
                ))
            } else {
                Err(Failure::failed(if ran.stderr.is_empty() {
                    "gh failed".to_owned()
                } else {
                    cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)
                }))
            }
        });
        // Whatever gh said, GitHub has the last word: a merge whose answer
        // was lost did happen.
        let after = self.pull_request_status(pr);
        match (&merged, &after) {
            (_, Ok(after)) if after.status.state == PullRequestState::Merged && at(after) => {}
            (Ok(said), Ok(after))
                if after.status.state == PullRequestState::Open
                    && said.to_ascii_lowercase().contains("merge queue") =>
            {
                return Ok(format!(
                    "Queued {short} at {} in the repository's merge queue by {}: GitHub merges it once the queue's checks pass.",
                    short_oid(&head),
                    method_name(merge.method)
                ));
            }
            (Err(failure), _) => {
                return Err(bad(format!(
                    "{short} was not merged: {}",
                    failure.error().message()
                )));
            }
            (Ok(_), Err(error)) => {
                return Err(bad(format!(
                    "gh merged {short}, but reading it back failed: {}",
                    error.message()
                )));
            }
            (Ok(_), Ok(after)) => {
                return Err(bad(format!(
                    "gh finished, but {short} is {} at {}. Check it on GitHub.",
                    state_name(after.status.state),
                    short_oid(&after.status.head_oid)
                )));
            }
        }
        let mut text = format!(
            "Merged {short} by {} at {}.",
            method_name(merge.method),
            short_oid(&head)
        );
        if merge.delete_branch {
            text.push(' ');
            text.push_str(&self.delete_head_branch(pr, &before));
        }
        Ok(text)
    }

    /// Deletes a merged pull request's head branch, only in its own
    /// repository and never the base or the default branch. Says what
    /// happened.
    fn delete_head_branch(&self, pr: &PullRequestRef, before: &Fetched) -> String {
        let branch = &before.status.head_branch;
        if !before
            .status
            .head_repository
            .eq_ignore_ascii_case(&owner_name(pr))
        {
            return "Its branch is in another repository, so it stays.".to_owned();
        }
        if *branch == before.status.base_branch || Some(branch) == before.default_branch.as_ref() {
            return format!(
                "Its branch {} is the base or default branch, so it stays.",
                one_line(branch)
            );
        }
        let (host, owner, name) = parts(&pr.repository);
        let reference = format!(
            "repos/{owner}/{name}/git/refs/heads/{}",
            encode_path(branch)
        );
        match self.gh_ok(
            &std::env::temp_dir(),
            &["api", "--hostname", host, "-X", "DELETE", &reference],
        ) {
            Ok(_) => format!("Deleted its branch {}.", one_line(branch)),
            Err(failure) => format!("Its branch stays: {}", failure.error().message()),
        }
    }

    /// The open pull request of the branch `folder` has checked out.
    pub(crate) fn branch_pull_request(
        &self,
        folder: &Path,
    ) -> Result<Option<PullRequestRef>, ServerError> {
        let lock = self.lock_for(folder)?;
        let _read = lock.read().unwrap_or_else(PoisonError::into_inner);
        match self.github.apply(folder, &GitPullRequestAction::Info)? {
            GitReply::PullRequest(Some(pr)) => Ok(PullRequestRef::from_url(&pr.url)),
            _ => Ok(None),
        }
    }

    /// Whether `folder`'s branch is the repository's default one, which no
    /// pull request comes from.
    pub(crate) fn on_default_branch(&self, folder: &Path) -> bool {
        let branch = super::read::summary(folder)
            .ok()
            .and_then(|summary| summary.branch);
        branch.is_some_and(|branch| self.github.default_branch(folder).as_deref() == Some(&*branch))
    }

    /// The branch `folder` has checked out and its commit.
    pub(crate) fn checkout(folder: &Path) -> Option<(String, String)> {
        let summary = super::read::summary(folder).ok()?;
        Some((summary.branch?, summary.head?))
    }

    /// Pushes `folder`'s branch and opens a pull request for it, never from
    /// the base or default branch. Checks that what GitHub made is what was
    /// pushed. Answers it, and how many uncommitted changes stayed out.
    pub(crate) fn create_pull_request(
        &self,
        folder: &Path,
        create: &muxy_protocol::PullRequestCreate,
    ) -> Result<(PullRequestRef, u32), ServerError> {
        let lock = self.lock_for(folder)?;
        let _write = lock.write().unwrap_or_else(PoisonError::into_inner);
        let identity = self.github.identity(folder)?;
        // Refused here, before anything is pushed; `apply` checks again.
        let planned = self
            .github
            .plan_create(folder, &identity, create.base.as_deref())?;
        let summary = super::read::summary(folder)?;
        let head = summary.head.clone().unwrap_or_default();
        let left_out = summary.changed;
        let action = GitPullRequestAction::Create {
            title: create.title.clone(),
            body: create.body.clone(),
            base_branch: Some(planned.base.clone()),
            draft: create.draft,
        };
        let GitReply::PullRequest(Some(pr)) = self.github.apply(folder, &action)? else {
            return Err(bad(
                "The pull request was created, but GitHub didn't say where",
            ));
        };
        let found = PullRequestRef::from_url(&pr.url).ok_or_else(|| {
            bad(format!(
                "The pull request was created at {}, but that page can't be read as one",
                pr.url
            ))
        })?;
        let status = self.pull_request_status(&found)?.status;
        let from_pushed = planned
            .pushed_repository
            .as_deref()
            .is_none_or(|pushed| pushed.eq_ignore_ascii_case(&status.head_repository));
        if !status.head_oid.eq_ignore_ascii_case(&head) || !from_pushed {
            return Err(bad(format!(
                "GitHub made {} ({}), but its head is {} from {}, not the {} that was pushed to {}. It was not linked: check it on GitHub.",
                found.short(),
                pr.url,
                short_oid(&status.head_oid),
                status.head_repository,
                short_oid(&head),
                planned.pushed_repository.as_deref().unwrap_or("the remote")
            )));
        }
        Ok((found, left_out))
    }

    /// `host/owner/name` of `folder`'s repository, as gh resolves it.
    pub(crate) fn repository_of(&self, folder: &Path) -> Result<String, ServerError> {
        let bytes = self
            .gh_ok(folder, &["repo", "view", "--json", "url"])
            .map_err(|failure| failure.error())?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| bad("gh's answer can't be read"))?;
        let url = value["url"].as_str().unwrap_or_default();
        let repository = url
            .strip_prefix("https://")
            .map(str::to_ascii_lowercase)
            .filter(|repository| muxy_protocol::is_repository(repository))
            .ok_or_else(|| bad("This folder's repository isn't on GitHub"))?;
        Ok(repository)
    }

    /// Lines about a repository's pull requests: number, state, branch,
    /// author and title.
    pub(crate) fn list_pull_requests(
        &self,
        repository: &str,
        filter: muxy_protocol::GitPullRequestFilter,
        limit: u32,
    ) -> Result<String, ServerError> {
        let state = match filter {
            muxy_protocol::GitPullRequestFilter::Open => "open",
            muxy_protocol::GitPullRequestFilter::Closed => "closed",
            muxy_protocol::GitPullRequestFilter::Merged => "merged",
            muxy_protocol::GitPullRequestFilter::All => "all",
        };
        let limit = limit.to_string();
        let bytes = self
            .gh_ok(
                &std::env::temp_dir(),
                &[
                    "pr",
                    "list",
                    "--repo",
                    repository,
                    "--state",
                    state,
                    "--limit",
                    &limit,
                    "--json",
                    "number,title,state,isDraft,headRefName,author,updatedAt",
                ],
            )
            .map_err(|failure| failure.error())?;
        let values: Vec<Value> =
            serde_json::from_slice(&bytes).map_err(|_| bad("gh's answer can't be read"))?;
        let mut text = String::new();
        for value in &values {
            let state = match (value["state"].as_str(), value["isDraft"].as_bool()) {
                (Some("OPEN"), Some(true)) => "draft",
                (Some("OPEN"), _) => "open",
                (Some("MERGED"), _) => "merged",
                _ => "closed",
            };
            let _ = writeln!(
                text,
                "#{} | {state} | {} | {} | {}",
                value["number"].as_u64().unwrap_or_default(),
                one_line(value["headRefName"].as_str().unwrap_or_default()),
                one_line(value["author"]["login"].as_str().unwrap_or_default()),
                one_line(value["title"].as_str().unwrap_or_default()),
            );
        }
        Ok(text)
    }

    /// Review threads, reviews, comments and the description of one, as text.
    pub(crate) fn pull_request_discussion(
        &self,
        pr: &PullRequestRef,
    ) -> Result<String, ServerError> {
        let (_, owner, name) = parts(&pr.repository);
        // `-f` sends variables as strings, which GraphQL won't take for an
        // `Int!`: the number, a `u64`, is written into the query.
        let query = DISCUSSION.replace("NUMBER", &pr.number.to_string());
        let (value, _) = self
            .graphql(&pr.repository, &query, &[("owner", owner), ("name", name)])
            .map_err(|failure| failure.error())?;
        let found = &value["data"]["repository"]["pullRequest"];
        if found.is_null() {
            return Err(bad(format!("GitHub has no pull request {}", pr.short())));
        }
        let viewer = value["data"]["viewer"]["login"]
            .as_str()
            .unwrap_or_default();
        Ok(discussion(found, viewer))
    }

    /// Its diff, at most `most` bytes.
    pub(crate) fn pull_request_diff(
        &self,
        pr: &PullRequestRef,
        most: usize,
    ) -> Result<(String, bool), ServerError> {
        let number = pr.number.to_string();
        let ran = self
            .gh(
                &std::env::temp_dir(),
                &[
                    "pr",
                    "diff",
                    &number,
                    "--repo",
                    &pr.repository,
                    "--color",
                    "never",
                ],
                Some(OUTPUT),
            )
            .map_err(|failure| failure.error())?;
        if !ran.success {
            return Err(Failure::failed(cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)).error());
        }
        let text = String::from_utf8_lossy(&ran.stdout);
        let longer = ran.cut || text.len() > most;
        Ok((cut(&text, most), longer))
    }

    /// The end of a GitHub Actions job's log, at most `most` bytes, however
    /// long the log is.
    pub(crate) fn job_log(
        &self,
        pr: &PullRequestRef,
        job: u64,
        most: usize,
    ) -> Result<(String, bool), ServerError> {
        let (host, owner, name) = parts(&pr.repository);
        let path = format!("repos/{owner}/{name}/actions/jobs/{job}/logs");
        let folder = std::env::temp_dir();
        // gh refuses to print logs with terminal colors (which are removed
        // below) unless told; one before that flag knows no such check.
        let tell = ["api", "--hostname", host, "--allow-escape-sequences", &path];
        let mut ran = self
            .gh(&folder, &tell, Some(most + 4096))
            .map_err(|failure| failure.error())?;
        if !ran.success && ran.stderr.contains("unknown flag") {
            ran = self
                .gh(
                    &folder,
                    &["api", "--hostname", host, &path],
                    Some(most + 4096),
                )
                .map_err(|failure| failure.error())?;
        }
        if !ran.success {
            return Err(Failure::failed(cut(&ran.stderr, MAX_PULL_REQUEST_TEXT)).error());
        }
        let text = String::from_utf8_lossy(&ran.stdout);
        let lines: Vec<&str> = text.lines().map(strip_timestamp).collect();
        let mut text = lines.join("\n");
        let mut longer = ran.cut;
        if text.len() > most {
            let mut start = text.len() - most;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text = text[start..].to_owned();
            longer = true;
        }
        Ok((strip_escapes(&text), longer))
    }

    /// Runs a workflow run's failed jobs again.
    pub(crate) fn rerun(&self, pr: &PullRequestRef, run: u64) -> Result<(), ServerError> {
        let run = run.to_string();
        self.gh_ok(
            &std::env::temp_dir(),
            &["run", "rerun", &run, "--failed", "--repo", &pr.repository],
        )
        .map(|_| ())
        .map_err(|failure| failure.error())
    }

    pub(crate) fn update_pull_request(
        &self,
        pr: &PullRequestRef,
        update: &muxy_protocol::PullRequestUpdate,
    ) -> Result<(), ServerError> {
        let number = pr.number.to_string();
        let folder = std::env::temp_dir();
        let mut args = vec![
            "pr",
            "edit",
            number.as_str(),
            "--repo",
            pr.repository.as_str(),
        ];
        if let Some(title) = &update.title {
            args.extend(["--title", title.trim()]);
        }
        if let Some(body) = &update.body {
            args.extend(["--body", body]);
        }
        if let Some(base) = &update.base {
            args.extend(["--base", base]);
        }
        if args.len() > 5 {
            self.gh_ok(&folder, &args)
                .map_err(|failure| failure.error())?;
        }
        if let Some(draft) = update.draft {
            let mut args = vec![
                "pr",
                "ready",
                number.as_str(),
                "--repo",
                pr.repository.as_str(),
            ];
            if draft {
                args.push("--undo");
            }
            self.gh_ok(&folder, &args)
                .map_err(|failure| failure.error())?;
        }
        Ok(())
    }

    pub(crate) fn comment_on_pull_request(
        &self,
        pr: &PullRequestRef,
        body: &str,
    ) -> Result<(), ServerError> {
        let number = pr.number.to_string();
        self.gh_ok(
            &std::env::temp_dir(),
            &[
                "pr",
                "comment",
                &number,
                "--repo",
                &pr.repository,
                "--body",
                body,
            ],
        )
        .map(|_| ())
        .map_err(|failure| failure.error())
    }
}

/// A branch name as a path of GitHub's API: each `/`-separated part
/// percent-encoded, so `fix#2` is never read as `fix`.
pub(crate) fn encode_path(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    for byte in branch.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Kills the process group `gh` leads, with what it started.
fn kill_group(id: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{id}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// What a failed `gh`'s message means, when it is one of the problems apps
/// show on their own.
fn classify(message: &str) -> Option<Failure> {
    let lower = message.to_ascii_lowercase();
    let detail = cut(message.trim(), MAX_PULL_REQUEST_TEXT);
    let problem = if lower.contains("rate limit") || lower.contains("secondary rate") {
        PullRequestProblem::RateLimited
    } else if lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
    {
        PullRequestProblem::SignedOut
    } else if lower.contains("could not resolve host")
        || lower.contains("no such host")
        || lower.contains("dial tcp")
        || lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("i/o timeout")
        || lower.contains("tls handshake timeout")
        || lower.contains("connection reset")
    {
        PullRequestProblem::Offline
    } else {
        return None;
    };
    Some(Failure { problem, detail })
}

const STATUS_FRAGMENT: &str = "fragment A on Actor { __typename login } fragment F on PullRequest { number url title state isDraft headRefOid headRefName baseRefName mergeable reviewDecision headRepository { nameWithOwner } reviewThreads(last: 100) { totalCount nodes { isResolved comments(first: 1) { nodes { authorAssociation author { ...A } } } } } reviews(last: 20) { totalCount nodes { state authorAssociation author { ...A } } } comments(last: 20) { totalCount nodes { authorAssociation author { ...A } } } commits(last: 1) { nodes { commit { oid statusCheckRollup { state contexts(first: 100) { totalCount nodes { __typename ... on CheckRun { name status conclusion detailsUrl databaseId checkSuite { workflowRun { databaseId } } } ... on StatusContext { context state targetUrl } } } } } } } }";

const DISCUSSION: &str = "query($owner: String!, $name: String!) { viewer { login } repository(owner: $owner, name: $name) { pullRequest(number: NUMBER) { body authorAssociation author { __typename login } reviewThreads(first: 50) { nodes { isResolved isOutdated path line comments(first: 4) { totalCount nodes { authorAssociation author { __typename login } body } } } } reviews(last: 10) { nodes { state body submittedAt authorAssociation author { __typename login } } } comments(last: 15) { totalCount nodes { body createdAt authorAssociation author { __typename login } } } } } }";

fn merge_methods(repository: &Value) -> Vec<GitMergeMethod> {
    [
        ("mergeCommitAllowed", GitMergeMethod::Merge),
        ("squashMergeAllowed", GitMergeMethod::Squash),
        ("rebaseMergeAllowed", GitMergeMethod::Rebase),
    ]
    .into_iter()
    .filter(|(key, _)| repository[*key].as_bool() == Some(true))
    .map(|(_, method)| method)
    .collect()
}

fn text_of(value: &Value) -> String {
    cut(value.as_str().unwrap_or_default(), MAX_PULL_REQUEST_TEXT)
}

fn https(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|url| url.starts_with("https://") && url.len() <= muxy_protocol::MAX_LINK_URL)
        .map(str::to_owned)
}

/// A pull request of the status query, or `None` when GitHub has none.
/// What a status read shares among its pull requests.
struct Context {
    merge_methods: Vec<GitMergeMethod>,
    default_branch: Option<String>,
    viewer: String,
    fetched: u64,
}

/// Who wrote `node`, and whether that may wake a thread.
fn said(node: &Value, viewer: &str) -> Said {
    let author = &node["author"];
    let login = cut(
        &one_line(author["login"].as_str().unwrap_or("someone")),
        100,
    );
    let trusted = matches!(
        node["authorAssociation"].as_str(),
        Some("OWNER" | "MEMBER" | "COLLABORATOR")
    ) || (!viewer.is_empty() && login.eq_ignore_ascii_case(viewer))
        // Only an app installed on the repository can write there as one.
        || author["__typename"] == "Bot";
    Said {
        login,
        trusted,
        what: node["state"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .replace('_', " "),
    }
}

#[allow(clippy::too_many_lines, reason = "One field after the other")]
fn parse_status(value: &Value, context: &Context) -> Option<Fetched> {
    let (merge_methods, fetched) = (context.merge_methods.clone(), context.fetched);
    let url = value["url"].as_str()?.to_owned();
    value["number"].as_u64()?;
    let state = match (value["state"].as_str()?, value["isDraft"].as_bool()) {
        ("MERGED", _) => PullRequestState::Merged,
        ("CLOSED", _) => PullRequestState::Closed,
        ("OPEN", Some(true)) => PullRequestState::Draft,
        _ => PullRequestState::Open,
    };
    let mut checks = Vec::new();
    let mut failed_jobs = Vec::new();
    let rollup = &value["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    let contexts = &rollup["contexts"]["nodes"];
    for context in contexts.as_array().into_iter().flatten().take(CHECKS) {
        let (name, check) = if context["__typename"] == "CheckRun" {
            let state = if context["status"] == "COMPLETED" {
                match context["conclusion"].as_str().unwrap_or_default() {
                    "SUCCESS" => CheckState::Passed,
                    "NEUTRAL" | "SKIPPED" | "STALE" => CheckState::Skipped,
                    _ => CheckState::Failed,
                }
            } else {
                CheckState::Pending
            };
            (text_of(&context["name"]), state)
        } else {
            let state = match context["state"].as_str().unwrap_or_default() {
                "SUCCESS" => CheckState::Passed,
                "FAILURE" | "ERROR" => CheckState::Failed,
                _ => CheckState::Pending,
            };
            (text_of(&context["context"]), state)
        };
        let url = https(&context["detailsUrl"]).or_else(|| https(&context["targetUrl"]));
        if check == CheckState::Failed
            && let Some(job) = context["databaseId"].as_u64()
        {
            failed_jobs.push((
                name.clone(),
                job,
                context["checkSuite"]["workflowRun"]["databaseId"].as_u64(),
            ));
        }
        checks.push(PullRequestCheck {
            name,
            state: check,
            url,
        });
    }
    let review = match value["reviewDecision"].as_str() {
        Some("APPROVED") => ReviewDecision::Approved,
        Some("CHANGES_REQUESTED") => ReviewDecision::ChangesRequested,
        Some("REVIEW_REQUIRED") => ReviewDecision::ReviewRequired,
        _ => ReviewDecision::None,
    };
    let threads = value["reviewThreads"]["nodes"].as_array();
    let unresolved = threads
        .into_iter()
        .flatten()
        .filter(|thread| thread["isResolved"] == false)
        .count();
    let count =
        |value: &Value| u32::try_from(value.as_u64().unwrap_or_default()).unwrap_or(u32::MAX);
    let recent = |nodes: &Value| -> Vec<Said> {
        nodes
            .as_array()
            .into_iter()
            .flatten()
            .map(|node| said(node, &context.viewer))
            .collect()
    };
    let counts = Counts {
        reviews: count(&value["reviews"]["totalCount"]),
        comments: count(&value["comments"]["totalCount"]),
        threads: count(&value["reviewThreads"]["totalCount"]),
        recent_reviews: recent(&value["reviews"]["nodes"]),
        recent_comments: recent(&value["comments"]["nodes"]),
        recent_threads: value["reviewThreads"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|thread| said(&thread["comments"]["nodes"][0], &context.viewer))
            .collect(),
    };
    let listed = contexts.as_array().map_or(0, Vec::len);
    let total = rollup["contexts"]["totalCount"].as_u64().unwrap_or(0);
    Some(Fetched {
        url,
        status: PullRequestStatus {
            title: text_of(&value["title"]),
            state,
            head_branch: text_of(&value["headRefName"]),
            head_oid: text_of(&value["headRefOid"]),
            base_branch: text_of(&value["baseRefName"]),
            head_repository: text_of(&value["headRepository"]["nameWithOwner"]),
            checks,
            review,
            unresolved: u32::try_from(unresolved).unwrap_or(u32::MAX),
            mergeable: match value["mergeable"].as_str() {
                Some("MERGEABLE") => Some(true),
                Some("CONFLICTING") => Some(false),
                _ => None,
            },
            merge_methods,
            fetched,
        },
        counts,
        failed_jobs,
        rollup: rollup["state"].as_str().map(str::to_owned),
        more_checks: total > u64::try_from(listed.min(CHECKS)).unwrap_or(u64::MAX),
        default_branch: context.default_branch.clone(),
    })
}

/// The discussion of a pull request as text: its description, unresolved
/// review threads, reviews with a text, and the latest comments.
fn discussion(found: &Value, viewer: &str) -> String {
    // Who has no write access is said, so their words weigh less.
    let login = |value: &Value| {
        let said = said(value, viewer);
        if said.trusted {
            said.login
        } else {
            format!("{} (no write access)", said.login)
        }
    };
    let body =
        |value: &Value, most: usize| cut(value["body"].as_str().unwrap_or_default().trim(), most);
    let mut text = format!(
        "Description by {}:\n{}\n",
        login(found),
        body(found, 8 * 1024)
    );
    let threads: Vec<&Value> = found["reviewThreads"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|thread| thread["isResolved"] == false)
        .collect();
    if !threads.is_empty() {
        let _ = writeln!(text, "\nUnresolved review threads ({}):", threads.len());
        for thread in threads {
            let place = match thread["line"].as_u64() {
                Some(line) => format!(
                    "{}:{line}",
                    one_line(thread["path"].as_str().unwrap_or("?"))
                ),
                None => one_line(thread["path"].as_str().unwrap_or("?")),
            };
            let outdated = if thread["isOutdated"] == true {
                " (outdated)"
            } else {
                ""
            };
            let _ = writeln!(text, "- {place}{outdated}");
            for comment in thread["comments"]["nodes"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    text,
                    "  {}: {}",
                    login(comment),
                    indent(&body(comment, 2048))
                );
            }
        }
    }
    let reviews: Vec<&Value> = found["reviews"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    if !reviews.is_empty() {
        text.push_str("\nReviews, oldest first:\n");
        for review in reviews {
            let state = review["state"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .replace('_', " ");
            let _ = write!(text, "- {} {state}", login(review));
            let said = body(review, 2048);
            if !said.is_empty() {
                let _ = write!(text, ": {}", indent(&said));
            }
            text.push('\n');
        }
    }
    let comments = found["comments"]["nodes"].as_array();
    let total = found["comments"]["totalCount"].as_u64().unwrap_or_default();
    if let Some(comments) = comments.filter(|comments| !comments.is_empty()) {
        let _ = writeln!(
            text,
            "\nComments ({total}, the latest {} shown):",
            comments.len()
        );
        for comment in comments {
            let _ = writeln!(
                text,
                "- {}: {}",
                login(comment),
                indent(&body(comment, 2048))
            );
        }
    }
    text
}

fn indent(text: &str) -> String {
    text.replace('\n', "\n    ")
}

fn one_line(text: &str) -> String {
    cut(&text.split_whitespace().collect::<Vec<_>>().join(" "), 300)
}

/// GitHub's log lines start with the time: `2026-12-24T13:45:36.1234567Z `.
fn strip_timestamp(line: &str) -> &str {
    let bytes = line.as_bytes();
    if bytes.len() > 20 && bytes[4] == b'-' && bytes[10] == b'T' {
        let end = line.get(..40).and_then(|start| start.find("Z "));
        if let Some(end) = end {
            return &line[end + 2..];
        }
    }
    line
}

/// `text` without terminal escape sequences.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // A control sequence ends at its final byte, 0x40 to 0x7E.
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' || (c.is_control() && c != '\n' && c != '\t') {
            continue;
        }
        out.push(c);
    }
    out
}

pub(crate) fn short_oid(oid: &str) -> &str {
    &oid[..oid.len().min(10)]
}

pub(crate) fn method_name(method: GitMergeMethod) -> &'static str {
    match method {
        GitMergeMethod::Merge => "a merge commit",
        GitMergeMethod::Squash => "squash",
        GitMergeMethod::Rebase => "rebase",
    }
}

pub(crate) fn state_name(state: PullRequestState) -> &'static str {
    match state {
        PullRequestState::Open => "open",
        PullRequestState::Draft => "a draft",
        PullRequestState::Merged => "merged",
        PullRequestState::Closed => "closed",
        PullRequestState::Unrecognized(_) => "in a state this build doesn't know",
    }
}

/// `owner/name` of the pull request's own repository.
fn owner_name(pr: &PullRequestRef) -> String {
    let (_, owner, name) = parts(&pr.repository);
    format!("{owner}/{name}")
}
