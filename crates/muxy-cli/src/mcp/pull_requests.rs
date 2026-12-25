//! Tools for pull requests: create, read, merge and watch them, and read
//! and rerun failed checks. The server does it with the GitHub CLI of its
//! computer; every call names the repository, so a fork is never taken for
//! its upstream.

use std::fmt::Write;

use muxy_protocol::{
    AgentReply, CheckState, GitMergeMethod, GitPullRequestFilter, OperationId, PullRequestCall,
    PullRequestCreate, PullRequestMerge, PullRequestRef, PullRequestState, PullRequestUpdate,
    ReviewDecision, ThreadPullRequests,
};
use serde_json::{Value, json};

use super::{Call, Tool};

const LISTED: u64 = 20;

/// The parameters of a tool about one pull request.
fn about(more: Value, required: &'static [&'static str]) -> (Value, &'static [&'static str]) {
    let mut parameters = json!({ "pr": { "type": "string" } });
    if let (Some(all), Value::Object(more)) = (parameters.as_object_mut(), more) {
        all.extend(more);
    }
    (parameters, required)
}

const BOOLEAN: fn() -> Value = || json!({ "type": "boolean" });

pub(super) const TOOLS: &[Tool] = &[
    Tool {
        name: "pull_request_create",
        description: "Push this thread's branch (never the default one) and open a pull request, linked to this thread.",
        parameters: || {
            (
                json!({
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "base": { "type": "string" },
                    "draft": BOOLEAN(),
                    "watch": BOOLEAN(),
                }),
                &["title", "body"],
            )
        },
        reads: false,
        destructive: true,
        run: create,
    },
    Tool {
        name: "pull_request_list",
        description: "This thread's pull requests and their checks; with `state` (open, closed, merged, all), a repository's.",
        parameters: || {
            (
                json!({
                    "state": { "type": "string" },
                    "repository": { "type": "string", "description": "owner/name" },
                    "limit": { "type": "integer" },
                }),
                &[],
            )
        },
        reads: true,
        destructive: false,
        run: list,
    },
    Tool {
        name: "pull_request_read",
        description: "A pull request (`pr`: owner/name#N or its URL, as in all these tools): head commit, base, checks, reviews, comments; `diff` adds the diff.",
        parameters: || about(json!({ "diff": BOOLEAN() }), &["pr"]),
        reads: true,
        destructive: false,
        run: |call| {
            let pr = pr(call)?;
            let diff = call.flag("diff")?;
            text(call, PullRequestCall::Read { pr, diff })
        },
    },
    Tool {
        name: "ci_logs",
        description: "The end of the logs of a pull request's failed checks.",
        parameters: || about(json!({ "bytes": { "type": "integer" } }), &["pr"]),
        reads: true,
        destructive: false,
        run: |call| {
            let pr = pr(call)?;
            let bytes = call
                .number("bytes")?
                .map_or(0, |bytes| u32::try_from(bytes).unwrap_or(u32::MAX));
            text(call, PullRequestCall::Logs { pr, bytes })
        },
    },
    Tool {
        name: "ci_rerun",
        description: "Rerun a linked pull request's failed GitHub Actions jobs.",
        parameters: || about(json!({}), &["pr"]),
        reads: false,
        destructive: true,
        run: |call| text(call, PullRequestCall::Rerun(pr(call)?)),
    },
    Tool {
        name: "pull_request_update",
        description: "Change a linked pull request's title, body, base or draft state.",
        parameters: || {
            about(
                json!({
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "base": { "type": "string" },
                    "draft": BOOLEAN(),
                }),
                &["pr"],
            )
        },
        reads: false,
        destructive: true,
        run: update,
    },
    Tool {
        name: "pull_request_comment",
        description: "Comment on a linked pull request.",
        parameters: || about(json!({ "body": { "type": "string" } }), &["pr", "body"]),
        reads: false,
        destructive: true,
        run: |call| {
            let pr = pr(call)?;
            let body = call.required("body")?.to_owned();
            text(call, PullRequestCall::Comment { pr, body })
        },
    },
    Tool {
        name: "pull_request_merge",
        description: "Merge a linked pull request at the head and base pull_request_read showed. despite_checks only if the user asked to merge with failed or running checks.",
        parameters: || {
            about(
                json!({
                    "method": { "type": "string", "description": "merge, squash or rebase" },
                    "expected_head": { "type": "string" },
                    "expected_base": { "type": "string" },
                    "despite_checks": BOOLEAN(),
                    "delete_branch": BOOLEAN(),
                }),
                &["pr", "method", "expected_head", "expected_base"],
            )
        },
        reads: false,
        destructive: true,
        run: merge,
    },
    Tool {
        name: "pull_request_link",
        description: "Link a pull request to this thread, for the user to see; `on` false unlinks.",
        parameters: || about(json!({ "on": BOOLEAN(), "watch": BOOLEAN() }), &["pr"]),
        reads: false,
        destructive: false,
        run: |call| {
            let pr = pr(call)?;
            if !on(call)? {
                return text(call, PullRequestCall::Unlink(pr));
            }
            let watch = call.flag("watch")?;
            text(call, PullRequestCall::Link { pr, watch })
        },
    },
    Tool {
        name: "pull_request_watch",
        description: "Get a message when a linked pull request's checks fail or pass, maintainers review or comment, it conflicts, merges or closes; `on` false stops. End your turn after.",
        parameters: || about(json!({ "on": BOOLEAN() }), &["pr"]),
        reads: false,
        destructive: false,
        run: |call| {
            let pr = pr(call)?;
            let on = on(call)?;
            text(call, PullRequestCall::Watch { pr, on })
        },
    },
];

/// `on`, true when left out.
fn on(call: &Call<'_>) -> Result<bool, String> {
    match call.arguments.get("on") {
        None | Some(Value::Null) => Ok(true),
        Some(_) => call.flag("on"),
    }
}

/// `owner/name`, `host/owner/name` or a page's URL, as the server names it.
pub(super) fn repository(text: &str) -> Result<String, String> {
    let text = text.trim().trim_end_matches('/');
    let text = text
        .strip_prefix("https://")
        .unwrap_or(text)
        .trim_end_matches(".git");
    let repository = match text.split('/').count() {
        2 => format!("github.com/{text}"),
        _ => text.to_owned(),
    };
    let (host, rest) = repository.split_once('/').unwrap_or_default();
    let repository = format!("{}/{rest}", host.to_ascii_lowercase());
    if muxy_protocol::is_repository(&repository) {
        Ok(repository)
    } else {
        Err(format!(
            "{text} is not a repository: give owner/name, or host/owner/name"
        ))
    }
}

fn pr(call: &Call<'_>) -> Result<PullRequestRef, String> {
    pull_request(call.required("pr")?)
}

/// `owner/name#N`, `host/owner/name#N` or a pull request's page.
pub(super) fn pull_request(text: &str) -> Result<PullRequestRef, String> {
    let text = text.trim();
    if let Some(found) = PullRequestRef::from_url(text.trim_end_matches('/')) {
        return Ok(found);
    }
    let (repository_text, number) = text
        .rsplit_once('#')
        .ok_or_else(|| format!("{text} is not owner/name#N or a pull request's URL"))?;
    let number = number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| format!("{number} is not a pull request number"))?;
    Ok(PullRequestRef {
        repository: repository(repository_text)?,
        number,
    })
}

/// Asks the server and answers with its text.
fn text(call: &Call<'_>, request: PullRequestCall) -> Result<String, String> {
    let caller = call.caller;
    match caller.ask(|client| client.pull_request_as_thread(caller.thread, request))? {
        AgentReply::Text(text) => Ok(text),
        AgentReply::PullRequests(reply) => Ok(linked(&reply)),
        _ => Err("Unexpected answer from Atur's server".to_owned()),
    }
}

fn create(call: &Call<'_>) -> Result<String, String> {
    let create = PullRequestCreate {
        title: call.required("title")?.trim().to_owned(),
        body: call.text("body")?.unwrap_or_default().to_owned(),
        base: call.text("base")?.map(|base| base.trim().to_owned()),
        draft: call.flag("draft")?,
        watch: call.flag("watch")?,
    };
    text(call, PullRequestCall::Create(create))
}

fn list(call: &Call<'_>) -> Result<String, String> {
    let filter = match call.text("state")? {
        None => {
            if call.text("repository")?.is_some() {
                GitPullRequestFilter::Open
            } else {
                return text(call, PullRequestCall::Status { refresh: true });
            }
        }
        Some("open") => GitPullRequestFilter::Open,
        Some("closed") => GitPullRequestFilter::Closed,
        Some("merged") => GitPullRequestFilter::Merged,
        Some("all") => GitPullRequestFilter::All,
        Some(other) => return Err(format!("{other} is not open, closed, merged or all")),
    };
    let repository = call.text("repository")?.map(repository).transpose()?;
    let limit = call.number("limit")?.unwrap_or(LISTED).clamp(1, 100);
    text(
        call,
        PullRequestCall::List {
            repository,
            filter,
            limit: u32::try_from(limit).unwrap_or(100),
        },
    )
}

fn update(call: &Call<'_>) -> Result<String, String> {
    let pr = pr(call)?;
    let draft = match call.arguments.get("draft") {
        None | Some(Value::Null) => None,
        Some(_) => Some(call.flag("draft")?),
    };
    let update = PullRequestUpdate {
        title: call.text("title")?.map(|title| title.trim().to_owned()),
        body: call.text("body")?.map(str::to_owned),
        base: call.text("base")?.map(|base| base.trim().to_owned()),
        draft,
    };
    if update == PullRequestUpdate::default() {
        return Err("Nothing to change: give title, body, base or draft".to_owned());
    }
    text(call, PullRequestCall::Update { pr, update })
}

fn merge(call: &Call<'_>) -> Result<String, String> {
    let pr = pr(call)?;
    let method = match call.required("method")?.trim() {
        "merge" => GitMergeMethod::Merge,
        "squash" => GitMergeMethod::Squash,
        "rebase" => GitMergeMethod::Rebase,
        other => return Err(format!("{other} is not merge, squash or rebase")),
    };
    let expected_head = call.required("expected_head")?.trim().to_ascii_lowercase();
    if !muxy_protocol::is_commit(&expected_head) {
        return Err(
            "expected_head must be the whole head commit SHA that pull_request_read shows"
                .to_owned(),
        );
    }
    let merge = PullRequestMerge {
        pr,
        method,
        expected_head,
        operation: OperationId::new(),
        delete_branch: call.flag("delete_branch")?,
        expected_base: Some(call.required("expected_base")?.trim().to_owned()),
        despite_checks: call.flag("despite_checks")?,
    };
    text(call, PullRequestCall::Merge(merge))
}

/// The thread's linked pull requests, one line each.
fn linked(reply: &ThreadPullRequests) -> String {
    let mut text = String::new();
    if let Some(problem) = reply.problem {
        let _ = writeln!(
            text,
            "GitHub could not be read now ({problem:?}): {}",
            reply.detail
        );
    }
    if reply.pull_requests.is_empty() {
        text.push_str("No pull requests are linked to this thread. pull_request_list with `state` lists a repository's.\n");
        return text;
    }
    for entry in &reply.pull_requests {
        let pr = &entry.linked.pr;
        let _ = write!(text, "{}", pr.short());
        if entry.linked.watch {
            text.push_str(" | watched");
        }
        if let Some(status) = &entry.status {
            let state = match status.state {
                PullRequestState::Open => "open",
                PullRequestState::Draft => "draft",
                PullRequestState::Merged => "merged",
                PullRequestState::Closed => "closed",
                PullRequestState::Unrecognized(_) => "?",
            };
            let (pending, passed, failed) = status.check_counts();
            let review = match status.review {
                ReviewDecision::Approved => "approved",
                ReviewDecision::ChangesRequested => "changes requested",
                ReviewDecision::ReviewRequired => "review required",
                _ => "no review decision",
            };
            let _ = write!(
                text,
                " | {state} | checks {failed} failed, {pending} running, {passed} passed | {review} | {} unresolved | head {}",
                status.unresolved, status.head_oid
            );
            if status.mergeable == Some(false) {
                text.push_str(" | conflicts");
            }
            let failing: Vec<&str> = status
                .checks
                .iter()
                .filter(|check| check.state == CheckState::Failed)
                .map(|check| check.name.as_str())
                .collect();
            if !failing.is_empty() {
                let _ = write!(text, " | failed: {}", failing.join(", "));
            }
        } else {
            text.push_str(" | not read yet");
        }
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_is_named_whole_whatever_form_the_agent_gives() {
        let twelve = |repository: &str| PullRequestRef {
            repository: repository.to_owned(),
            number: 12,
        };
        for given in [
            "acme/atur#12",
            "github.com/acme/atur#12",
            "https://github.com/acme/atur/pull/12",
            "https://github.com/acme/atur/pull/12/",
        ] {
            assert_eq!(
                pull_request(given),
                Ok(twelve("github.com/acme/atur")),
                "{given}"
            );
        }
        for bad in [
            "acme/atur",
            "acme/atur#0",
            "acme/atur#x",
            "#12",
            "https://github.com/acme/atur/issues/12",
        ] {
            assert!(pull_request(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn repositories_are_named_whole_whatever_form_the_agent_gives() {
        for given in [
            "acme/atur",
            "github.com/acme/atur",
            "https://github.com/acme/atur",
            "https://GitHub.com/acme/atur.git/",
        ] {
            assert_eq!(
                repository(given).as_deref(),
                Ok("github.com/acme/atur"),
                "{given}"
            );
        }
        assert_eq!(
            repository("git.corp.example/team/tool").as_deref(),
            Ok("git.corp.example/team/tool")
        );
        for bad in ["atur", "acme/../x", "a/b/c/d", "acme/at ur", ""] {
            assert!(repository(bad).is_err(), "{bad}");
        }
    }
}
