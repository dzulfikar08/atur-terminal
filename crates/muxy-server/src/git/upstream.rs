//! What a branch's commits add up to against the branch it is compared with.

use super::{Result, run, text};
use muxy_protocol::GitUpstreamStat;
use std::path::Path;

/// The commits of the checked-out branch against its upstream branch, or
/// against the remote's default branch when it has no upstream. `None` when
/// there is nothing to compare with: a detached or unborn HEAD, no such
/// branch, or histories that share no commit.
pub(super) fn stat(repository: &Path) -> Result<Option<GitUpstreamStat>> {
    let on_branch = run(repository, &["symbolic-ref", "--quiet", "HEAD"]).is_ok();
    let has_commit = run(repository, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    if !on_branch || !has_commit {
        return Ok(None);
    }
    let Some(reference) = reference(repository) else {
        return Ok(None);
    };
    // Unrelated histories have no merge base, so a three-dot diff would fail.
    if run(repository, &["merge-base", "HEAD", &reference]).is_err() {
        return Ok(None);
    }
    let range = format!("{reference}...HEAD");
    let numstat = run(
        repository,
        &[
            "diff",
            "--numstat",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            &range,
            "--",
        ],
    )?;
    let (files, additions, deletions) = totals(&numstat);
    Ok(Some(GitUpstreamStat {
        reference,
        files,
        additions,
        deletions,
    }))
}

/// The URL of the `origin` remote with any credentials removed, or `None`
/// when there is no such remote.
pub(super) fn remote_url(repository: &Path) -> Option<String> {
    let output = run(repository, &["remote", "get-url", "origin"]).ok()?;
    text(&output)
        .ok()
        .map(|url| without_credentials(url.trim()))
        .filter(|url| !url.is_empty() && !url.starts_with('-'))
}

/// `url` without the user and password of a `scheme://user:token@host/…`
/// form. The scp form `git@host:path` carries no secret and stays as is.
fn without_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{tail}")
}

/// The branch to compare with: the upstream of the current branch, else the
/// remote's default branch.
fn reference(repository: &Path) -> Option<String> {
    let name = |args: &[&str]| {
        run(repository, args)
            .ok()
            .and_then(|bytes| text(&bytes).ok())
            .filter(|name| !name.is_empty() && !name.starts_with('-'))
    };
    name(&[
        "rev-parse",
        "--abbrev-ref",
        "--symbolic-full-name",
        "@{upstream}",
    ])
    .or_else(|| {
        name(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
    })
    .or_else(|| {
        ["origin/main", "origin/master"]
            .into_iter()
            .find_map(|candidate| {
                run(
                    repository,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/remotes/{candidate}"),
                    ],
                )
                .ok()
                .map(|_| candidate.to_owned())
            })
    })
}

/// Files, added lines and removed lines of `git diff --numstat` output. A
/// binary file counts as a file with no lines.
fn totals(numstat: &[u8]) -> (u32, u64, u64) {
    let mut files = 0_u32;
    let (mut additions, mut deletions) = (0_u64, 0_u64);
    for line in numstat
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let mut parts = line.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(removed), Some(_)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        files = files.saturating_add(1);
        additions = additions.saturating_add(count(added));
        deletions = deletions.saturating_add(count(removed));
    }
    (files, additions, deletions)
}

/// A count of `--numstat`; `-` (binary) and anything unreadable is 0.
fn count(field: &[u8]) -> u64 {
    std::str::from_utf8(field)
        .ok()
        .and_then(|field| field.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{totals, without_credentials};

    #[test]
    fn numstat_adds_up_text_files_and_counts_binary_ones_without_lines() {
        assert_eq!(totals(b""), (0, 0, 0));
        assert_eq!(
            totals(b"3\t1\tsrc/a.rs\n-\t-\timage.png\n10\t0\told.rs => new.rs\n"),
            (3, 13, 1)
        );
        // A line without its three fields is not a file.
        assert_eq!(totals(b"garbage\n2\t2\tok\n"), (1, 2, 2));
    }

    #[test]
    fn credentials_of_a_url_remote_are_dropped() {
        for (remote, plain) in [
            (
                "https://user:token@github.com/acme/atur.git",
                "https://github.com/acme/atur.git",
            ),
            (
                "https://token@github.com/acme/atur.git",
                "https://github.com/acme/atur.git",
            ),
            (
                "https://a@b:c@git.example.org:8443/x/y",
                "https://git.example.org:8443/x/y",
            ),
            (
                "ssh://git@github.com/acme/atur.git",
                "ssh://github.com/acme/atur.git",
            ),
            // An `@` after the host belongs to the path.
            (
                "https://github.com/acme/at@ur.git",
                "https://github.com/acme/at@ur.git",
            ),
            (
                "git@github.com:acme/atur.git",
                "git@github.com:acme/atur.git",
            ),
            ("/srv/git/atur.git", "/srv/git/atur.git"),
        ] {
            assert_eq!(without_credentials(remote), plain, "{remote:?}");
        }
    }
}
