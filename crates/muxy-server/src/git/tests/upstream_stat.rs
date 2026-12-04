use super::extensions::{commit, remote};
use super::*;
use muxy_protocol::GitUpstreamStat;

fn stat(repo: &Repo) -> Option<GitUpstreamStat> {
    let GitReply::UpstreamStat(stat) = repo.git(GitAction::UpstreamStat).unwrap() else {
        panic!()
    };
    stat
}

#[test]
fn a_branch_without_any_remote_has_nothing_to_compare_with() {
    let repo = Repo::new(true);
    assert_eq!(stat(&repo), None);
    // Nor does a repository with no commit yet.
    assert_eq!(stat(&Repo::new(false)), None);
}

#[test]
fn commits_are_counted_against_the_upstream_not_the_working_tree() {
    let repo = Repo::new(true);
    remote(&repo);
    repo.git(GitAction::Push {
        set_upstream: false,
    })
    .unwrap();
    assert_eq!(
        stat(&repo),
        Some(GitUpstreamStat {
            reference: "origin/main".into(),
            files: 0,
            additions: 0,
            deletions: 0,
        })
    );
    std::fs::write(repo.path.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(repo.path.join("b.txt"), "x\n").unwrap();
    commit(&repo, "add two files");
    std::fs::write(repo.path.join("a.txt"), "one\nthree\n").unwrap();
    commit(&repo, "drop a line");
    // Uncommitted work is not part of it.
    std::fs::write(repo.path.join("a.txt"), "changed again\n").unwrap();
    assert_eq!(
        stat(&repo),
        Some(GitUpstreamStat {
            reference: "origin/main".into(),
            files: 2,
            additions: 3,
            deletions: 0,
        })
    );
}

#[test]
fn a_branch_without_upstream_is_compared_with_the_remote_default_branch() {
    let repo = Repo::new(true);
    remote(&repo);
    repo.git(GitAction::Push {
        set_upstream: false,
    })
    .unwrap();
    repo.git(GitAction::CreateBranch("feature".into())).unwrap();
    std::fs::write(repo.path.join("new.txt"), "hello\n").unwrap();
    commit(&repo, "feature work");
    assert_eq!(repo.summary().upstream, None);
    assert_eq!(
        stat(&repo),
        Some(GitUpstreamStat {
            reference: "origin/main".into(),
            files: 1,
            additions: 1,
            deletions: 0,
        })
    );
    // Once pushed, the branch's own upstream is the reference.
    repo.git(GitAction::Push { set_upstream: true }).unwrap();
    let pushed = stat(&repo).unwrap();
    assert_eq!(
        (pushed.reference.as_str(), pushed.files),
        ("origin/feature", 0)
    );
}

#[test]
fn a_detached_head_has_nothing_to_compare_with() {
    let repo = Repo::new(true);
    remote(&repo);
    repo.git(GitAction::Push {
        set_upstream: false,
    })
    .unwrap();
    let head = repo.summary().head.unwrap();
    run(&repo.path, &["checkout", "--detach", &head]).unwrap();
    assert_eq!(stat(&repo), None);
}

fn remote_url(repo: &Repo) -> Option<String> {
    let GitReply::RemoteUrl(url) = repo.git(GitAction::RemoteUrl).unwrap() else {
        panic!()
    };
    url
}

#[test]
fn the_origin_url_is_read_as_stored_and_absent_without_a_remote() {
    let repo = Repo::new(true);
    assert_eq!(remote_url(&repo), None);
    remote(&repo);
    let url = remote_url(&repo).unwrap();
    assert!(!url.is_empty() && !url.contains('\n'), "{url:?}");
}

#[test]
fn credentials_in_the_origin_url_never_leave_the_server() {
    let repo = Repo::new(true);
    run(
        &repo.path,
        &[
            "remote",
            "add",
            "origin",
            "https://user:s3cret@github.com/acme/atur.git",
        ],
    )
    .unwrap();
    assert_eq!(
        remote_url(&repo).as_deref(),
        Some("https://github.com/acme/atur.git")
    );
}
