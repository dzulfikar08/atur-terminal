use muxy_protocol::{
    GitAction, GitDiff, GitDiffRequest, GitMergeMethod, GitPullRequestAction as Pr,
    GitPullRequestFilter, GitPushDestination, GitRequest, ProjectId, ServerPath,
};

#[test]
fn extension_requests_reject_missing_values_option_injection_and_excessive_limits() {
    let mut actions = vec![
        GitAction::Commit {
            message: " \n".into(),
            stage_all: true,
        },
        GitAction::Commit {
            message: "x".repeat(65537),
            stage_all: false,
        },
        GitAction::Log {
            max_count: 1001,
            skip: 0,
        },
        GitAction::Diff(GitDiffRequest::default()),
        GitAction::Diff(GitDiffRequest {
            raw: true,
            line_limit: Some(100_001),
            ..GitDiffRequest::default()
        }),
        GitAction::Diff(GitDiffRequest {
            path: Some(ServerPath(vec![0])),
            ..GitDiffRequest::default()
        }),
        GitAction::Checkout("--orphan".into()),
        GitAction::CherryPick("HEAD..main".into()),
        GitAction::Revert(String::new()),
        GitAction::DeleteLocalBranch {
            name: "--all".into(),
            force: true,
        },
        GitAction::DeleteRemoteBranch("--all".into()),
        GitAction::CreateTag {
            name: "--delete".into(),
            hash: "abcd".into(),
        },
        GitAction::PullRequest(Pr::Close { number: 0 }),
        GitAction::PullRequest(Pr::List {
            filter: GitPullRequestFilter::All,
            limit: 201,
            checks: true,
        }),
        GitAction::PullRequest(Pr::Diff {
            number: 42,
            line_limit: Some(0),
        }),
        GitAction::PullRequest(Pr::Create {
            title: "Title".into(),
            body: "\0".into(),
            base_branch: None,
            draft: false,
        }),
        GitAction::PullRequest(Pr::Merge {
            number: 42,
            method: GitMergeMethod::Merge,
            delete_branch: false,
            expected_head: Some("HEAD~1".into()),
        }),
        GitAction::ChangesPreview {
            line_limit: Some(0),
        },
        GitAction::CommitAll {
            message: "Message".into(),
            expected_head: None,
            expected_tree: "--amend".into(),
        },
        GitAction::CommitAll {
            message: " ".into(),
            expected_head: None,
            expected_tree: "abc123".into(),
        },
        GitAction::PublishBranch {
            branch: "feature".into(),
            destination: GitPushDestination {
                remote: "--mirror".into(),
                branch: "feature".into(),
            },
        },
        GitAction::SwitchToBase("--detach".into()),
    ];
    actions.push(GitAction::Stage(vec![ServerPath(b"file".to_vec()); 4097]));
    for action in actions {
        assert!(
            GitRequest {
                project: ProjectId::new(),
                action
            }
            .validate()
            .is_err()
        );
    }
}

#[test]
fn diffs_from_builds_before_the_binary_flag_read_as_text() -> Result<(), Box<dyn std::error::Error>>
{
    // [rows, additions, deletions, truncated], as written before the flag existed.
    let mut older = Vec::new();
    minicbor::Encoder::new(&mut older)
        .array(4)?
        .array(0)?
        .u64(1)?
        .u64(2)?
        .bool(false)?;
    let diff: GitDiff = minicbor::decode(&older)?;
    assert_eq!((diff.additions, diff.deletions, diff.binary), (1, 2, false));
    Ok(())
}

#[test]
fn upstream_stat_survives_a_round_trip_and_newer_fields_are_skipped()
-> Result<(), Box<dyn std::error::Error>> {
    use muxy_protocol::{GitReply, GitUpstreamStat};

    let stat = GitUpstreamStat {
        reference: "origin/main".into(),
        files: 3,
        additions: 120,
        deletions: 45,
    };
    for reply in [
        GitReply::UpstreamStat(Some(stat.clone())),
        GitReply::UpstreamStat(None),
    ] {
        let bytes = minicbor::to_vec(&reply)?;
        assert_eq!(minicbor::decode::<GitReply>(&bytes)?, reply);
    }
    let action = minicbor::to_vec(GitAction::UpstreamStat)?;
    assert_eq!(
        minicbor::decode::<GitAction>(&action)?,
        GitAction::UpstreamStat
    );
    assert!(
        GitRequest {
            project: ProjectId::new(),
            action: GitAction::UpstreamStat,
        }
        .validate()
        .is_ok()
    );

    // A build that appended a field after `deletions` is still read.
    let mut newer = Vec::new();
    minicbor::Encoder::new(&mut newer)
        .array(5)?
        .str("origin/main")?
        .u32(3)?
        .u64(120)?
        .u64(45)?
        .str("a newer field")?;
    assert_eq!(minicbor::decode::<GitUpstreamStat>(&newer)?, stat);
    Ok(())
}

#[test]
fn the_remote_url_request_and_reply_have_their_own_numbers()
-> Result<(), Box<dyn std::error::Error>> {
    use muxy_protocol::GitReply;

    let action = minicbor::to_vec(GitAction::RemoteUrl)?;
    // The variant number leads the array, as for the other actions.
    assert_eq!(minicbor::Decoder::new(&action).array()?, Some(2));
    assert_eq!(minicbor::Decoder::new(&action[1..]).u32()?, 38);
    assert_eq!(
        minicbor::decode::<GitAction>(&action)?,
        GitAction::RemoteUrl
    );
    assert!(
        GitRequest {
            project: ProjectId::new(),
            action: GitAction::RemoteUrl,
        }
        .validate()
        .is_ok()
    );
    for reply in [
        GitReply::RemoteUrl(Some("https://github.com/owner/repo.git".into())),
        GitReply::RemoteUrl(None),
    ] {
        let bytes = minicbor::to_vec(&reply)?;
        assert_eq!(minicbor::decode::<GitReply>(&bytes)?, reply);
    }
    Ok(())
}
