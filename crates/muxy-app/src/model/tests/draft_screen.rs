use super::git::registered_current_project;
use super::*;
use muxy_client::ClientError;
use muxy_protocol::{
    AgentProvider, ErrorCode, ErrorReply, GitAction, GitBranch, GitReply, GitRequest, GitSummary,
    GitUpstreamStat,
};
use std::os::unix::ffi::OsStrExt as _;

fn branch(name: &str, current: bool) -> GitBranch {
    GitBranch {
        name: name.into(),
        current,
        checked_out: current,
        default: name == "main",
    }
}

fn reply(
    model: &mut AppModel,
    project: ProjectId,
    action: GitAction,
    reply: GitReply,
    cx: &mut Context<AppModel>,
) {
    model.receive_git(&GitRequest { project, action }, Ok(reply), cx);
}

#[gpui::test]
fn a_new_thread_offers_its_repositorys_branches_changes_and_a_worktree(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, _requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        model.sync_threads(window, cx);
        let thread = model.threads.views.values().next().expect("a view").clone();
        // Nothing is known of the repository yet.
        let before = thread.read(cx).place().cloned().expect("a place");
        let draft = before.draft.expect("a new thread's extras");
        assert!(draft.repo.is_none());
        assert!(!draft.is_home);
        assert_eq!(draft.root, project);

        let summary = GitSummary {
            branch: Some("feature".into()),
            upstream: Some("origin/feature".into()),
            ahead: 2,
            changed: 3,
            ..GitSummary::default()
        };
        reply(
            model,
            project,
            GitAction::Summary,
            GitReply::Summary(Some(summary)),
            cx,
        );
        reply(
            model,
            project,
            GitAction::Branches,
            GitReply::Branches(vec![branch("main", false), branch("feature", true)]),
            cx,
        );
        let stat = GitUpstreamStat {
            reference: "origin/main".into(),
            files: 4,
            additions: 90,
            deletions: 12,
        };
        reply(
            model,
            project,
            GitAction::UpstreamStat,
            GitReply::UpstreamStat(Some(stat.clone())),
            cx,
        );
        let place = thread.read(cx).place().cloned().expect("a place");
        let draft = place.draft.expect("a new thread's extras");
        let repo = draft.repo.expect("the repository");
        assert_eq!(repo.branches.len(), 2);
        assert_eq!((repo.ahead, repo.uncommitted), (2, 3));
        assert_eq!(repo.tracking.as_deref(), Some("origin/feature"));
        assert_eq!(repo.vs_upstream, Some(stat));

        // A worktree goes where the settings say, named by its branch.
        let plan = draft.worktree.expect("a worktree plan");
        let name = model.state.project(project).expect("project").name.clone();
        let expected = std::env::home_dir()
            .expect("home")
            .join(".atur-terminal/worktrees")
            .join(muxy_app_core::settings::sanitized_component(
                &name, "project",
            ))
            .join("atur-fix");
        assert_eq!(plan.directory("atur-fix"), Ok(expected));
    });
}

#[gpui::test]
fn an_older_server_without_the_upstream_stat_leaves_the_row_out_quietly(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.git.projects.entry(project).or_default().upstream = Some(GitUpstreamStat {
            reference: "origin/main".into(),
            files: 1,
            additions: 1,
            deletions: 0,
        });
        model.receive_git(
            &GitRequest {
                project,
                action: GitAction::UpstreamStat,
            },
            Err(ClientError::Server(ErrorReply {
                code: ErrorCode::Unsupported,
                message: "unsupported".into(),
            })),
            cx,
        );
        let repository = model.git.projects.get(&project).expect("repository");
        assert_eq!(repository.upstream, None);
        assert!(
            repository.has_loaded(&GitAction::UpstreamStat),
            "not asked again"
        );
        assert!(model.error.is_none(), "a read nobody asked for stays quiet");
    });
}

#[gpui::test]
fn starting_without_a_project_moves_the_draft_to_home_with_its_text(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let home = state.home().id;
    let (boot, _requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        model.sync_threads(window, cx);
        let pane = model.active_pane().expect("the draft's pane");
        let thread = model.threads.views.get(&pane).expect("a view").clone();
        thread.update(cx, |view, cx| view.set_typed("sort out the build", cx));
        model.start_thread_without_project(pane, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |model, window, cx| {
        model.sync_threads(window, cx);
        let places = model.state.thread_places();
        assert_eq!(places.len(), 1, "the old draft closed");
        assert_eq!(places[0].project, home);
        assert_eq!(places[0].thread.agent, AgentProvider::Codex);
        let thread = model
            .threads
            .views
            .get(&places[0].pane)
            .expect("a view")
            .clone();
        assert_eq!(thread.read(cx).typed(cx), "sort out the build");
        let draft = thread
            .read(cx)
            .place()
            .and_then(|place| place.draft.clone())
            .expect("extras");
        assert!(draft.is_home, "nowhere further to go");

        // Already in Home: nothing moves.
        model.start_thread_without_project(places[0].pane, cx);
    });
    cx.run_until_parked();
    view.update(cx, |model, _| {
        assert_eq!(model.state.thread_places().len(), 1);
    });
}

#[gpui::test]
fn a_thread_started_in_a_worktree_keeps_its_folder(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Claude, cx);
        let pane = model.active_pane().expect("the draft's pane");
        model.thread_relocated(pane, "/work/atur.feature".into(), cx);
        let places = model.state.thread_places();
        assert_eq!(
            places[0].directory,
            std::path::Path::new("/work/atur.feature")
        );
        assert_eq!(places[0].project, project, "the pane stays in its project");
    });
}

#[gpui::test]
fn a_draft_in_a_worktree_changes_the_worktree_but_makes_worktrees_under_the_parent(
    cx: &mut TestAppContext,
) {
    let (mut state, parent) = registered_current_project();
    let child = ProjectId::new();
    let mut projects: Vec<_> = state
        .projects()
        .iter()
        .map(muxy_app_core::Project::descriptor)
        .collect();
    let mut descriptor = state.project(parent).expect("parent").descriptor();
    descriptor.id = child;
    let folder = std::env::temp_dir().join(format!("atur-draft-worktree-{child}"));
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join(".git"), "gitdir: /tmp/unused").expect("marker");
    descriptor.directory = muxy_protocol::ServerPath(folder.as_os_str().as_bytes().to_vec());
    descriptor.parent_id = Some(parent);
    descriptor.kind = Some(muxy_app_core::ProjectKind::Worktree);
    projects.push(descriptor);
    state
        .apply_catalog(
            ServerId::local(),
            &muxy_protocol::CatalogPage {
                server: muxy_protocol::ServerIdentity::from_u128(1),
                home: state.home().id,
                revision: 1,
                projects,
                next: None,
                legacy_home: None,
            },
        )
        .expect("catalog");
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.state.select_project(child).expect("worktree");
        model.new_thread(child, AgentProvider::Codex, cx);
        assert!(model.error.is_none(), "{:?}", model.error);
        model.sync_threads(window, cx);
        let places = model.state.thread_places();
        assert_eq!(places.len(), 1);
        let thread = model
            .threads
            .views
            .get(&places[0].pane)
            .expect("a view")
            .clone();
        assert_eq!(thread.read(cx).project(), child);
        // Commit, push, switch and create go where the card's state is from.
        assert_eq!(thread.read(cx).git_target(), child);
        let draft = thread
            .read(cx)
            .place()
            .and_then(|place| place.draft.clone())
            .expect("extras");
        assert_eq!(draft.root, parent, "worktrees are made under the parent");
        assert!(draft.worktrees.contains(&child));
    });
    std::fs::remove_dir_all(folder).ok();
}

/// The current project with a worktree project of its own under it, whose
/// folder exists.
fn with_worktree() -> (AppState, ProjectId, ProjectId, PathBuf) {
    let (mut state, parent) = registered_current_project();
    let child = ProjectId::new();
    let mut projects: Vec<_> = state
        .projects()
        .iter()
        .map(muxy_app_core::Project::descriptor)
        .collect();
    let mut descriptor = state.project(parent).expect("parent").descriptor();
    descriptor.id = child;
    let folder = std::env::temp_dir().join(format!("atur-started-worktree-{child}"));
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join(".git"), "gitdir: /tmp/unused").expect("marker");
    descriptor.directory = muxy_protocol::ServerPath(folder.as_os_str().as_bytes().to_vec());
    descriptor.parent_id = Some(parent);
    descriptor.kind = Some(muxy_app_core::ProjectKind::Worktree);
    projects.push(descriptor);
    state
        .apply_catalog(
            ServerId::local(),
            &muxy_protocol::CatalogPage {
                server: muxy_protocol::ServerIdentity::from_u128(1),
                home: state.home().id,
                revision: 1,
                projects,
                next: None,
                legacy_home: None,
            },
        )
        .expect("catalog");
    (state, parent, child, folder)
}

/// Answers the reads a thread screen asks of `project` one after the other,
/// as Git does, and returns every request seen, the first one included. All
/// are about `project`.
fn read_in_turn(
    model: &mut AppModel,
    project: ProjectId,
    requests: &std::sync::mpsc::Receiver<(u64, Work)>,
    cx: &mut Context<AppModel>,
) -> Vec<(ProjectId, GitAction)> {
    let asked = || -> Vec<_> {
        requests
            .try_iter()
            .filter_map(|(_, work)| match work {
                Work::Git(request) => Some((request.project, request.action)),
                _ => None,
            })
            .collect()
    };
    let mut seen = asked();
    assert_eq!(seen, [(project, GitAction::Changes)]);
    reply(
        model,
        project,
        GitAction::Changes,
        GitReply::Changes(Vec::new()),
        cx,
    );
    seen.extend(asked());
    reply(
        model,
        project,
        GitAction::UpstreamStat,
        GitReply::UpstreamStat(None),
        cx,
    );
    seen.extend(asked());
    reply(
        model,
        project,
        GitAction::Branches,
        GitReply::Branches(Vec::new()),
        cx,
    );
    seen.extend(asked());
    assert!(seen.iter().all(|(asked, _)| *asked == project), "{seen:?}");
    seen
}

#[gpui::test]
fn a_started_thread_in_a_worktree_shows_and_changes_the_worktrees_repository(
    cx: &mut TestAppContext,
) {
    let (state, parent, child, folder) = with_worktree();
    let (boot, requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.state.select_project(parent).expect("parent");
        model.new_thread(parent, AgentProvider::Codex, cx);
        let pane = model.active_pane().expect("the thread's pane");
        // The thread started in the worktree the draft made, and kept it.
        model
            .state
            .set_thread_session(pane, SessionId::new(7).expect("session"))
            .expect("session");
        model
            .state
            .set_thread_directory(pane, folder.clone())
            .expect("directory");
        model.sync_threads(window, cx);
        let thread = model.threads.views.get(&pane).expect("a view").clone();
        assert!(!thread.read(cx).is_draft());
        assert_eq!(
            thread.read(cx).project(),
            parent,
            "the pane keeps its project"
        );

        // Branch, changes, commit and push are the worktree's.
        assert_eq!(thread.read(cx).git_target(), child);
        assert!(model.threads.thread_projects.contains(&child));
        assert!(!model.threads.thread_projects.contains(&parent));
        let later = read_in_turn(model, child, &requests, cx);
        assert!(
            later
                .iter()
                .any(|(_, action)| *action == GitAction::RemoteUrl),
            "the origin is read for Create PR: {later:?}"
        );

        let summary = GitSummary {
            branch: Some("atur-fix".into()),
            changed: 2,
            ..GitSummary::default()
        };
        reply(
            model,
            child,
            GitAction::Summary,
            GitReply::Summary(Some(summary)),
            cx,
        );
        reply(
            model,
            child,
            GitAction::Branches,
            GitReply::Branches(vec![branch("atur-fix", true), branch("main", false)]),
            cx,
        );
        reply(
            model,
            child,
            GitAction::RemoteUrl,
            GitReply::RemoteUrl(Some("git@github.com:acme/atur.git".into())),
            cx,
        );
        let place = thread.read(cx).place().cloned().expect("a place");
        assert_eq!(place.git_project, Some(child));
        assert_eq!(place.branch.as_deref(), Some("atur-fix"));
        let repo = place
            .draft
            .and_then(|draft| draft.repo)
            .expect("the repository");
        assert_eq!(repo.uncommitted, 2);
        assert_eq!(
            repo.remote_url.as_deref(),
            Some("git@github.com:acme/atur.git")
        );
        // The parent's repository was never read for this thread.
        assert!(
            model
                .git
                .projects
                .get(&parent)
                .is_none_or(|repository| repository.summary.is_none())
        );
    });
    std::fs::remove_dir_all(folder).ok();
}

#[gpui::test]
fn a_thread_in_the_projects_own_folder_acts_on_the_project() {
    let mut state = AppState::bootstrap().expect("state");
    let home = state.home().id;
    let directory = state.project(home).expect("home").directory.clone();
    let projects = state.projects().to_vec();
    assert_eq!(
        super::super::threads::git_project_for(&projects, home, &directory),
        home
    );
    // An unknown folder, or an unknown project, keeps the pane's own.
    assert_eq!(
        super::super::threads::git_project_for(
            &projects,
            home,
            std::path::Path::new("/nowhere/else")
        ),
        home
    );
    let stranger = ProjectId::new();
    assert_eq!(
        super::super::threads::git_project_for(&projects, stranger, &directory),
        stranger
    );
    state.refresh_project_statuses();
}

#[gpui::test]
fn starting_without_a_project_carries_images_and_quotes_too(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let home = state.home().id;
    let (boot, _requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let carry = crate::views::thread::Carry {
        text: "look at this".into(),
        images: vec![muxy_protocol::PromptImage {
            media_type: "image/png".into(),
            data: vec![1, 2, 3],
        }],
        quotes: vec![("quoted line".into(), "why?".into())],
    };
    let expected = carry.clone();
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        model.sync_threads(window, cx);
        let pane = model.active_pane().expect("the draft's pane");
        let thread = model.threads.views.get(&pane).expect("a view").clone();
        thread.update(cx, |view, cx| view.restore(carry, window, cx));
        model.start_thread_without_project(pane, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |model, window, cx| {
        model.sync_threads(window, cx);
        let places = model.state.thread_places();
        assert_eq!(places[0].project, home);
        let thread = model
            .threads
            .views
            .get(&places[0].pane)
            .expect("a view")
            .clone();
        assert_eq!(thread.read(cx).carry(cx), expected);
    });
}

#[gpui::test]
fn a_server_that_cannot_tell_the_origin_only_hides_create_pr(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.receive_git(
            &GitRequest {
                project,
                action: GitAction::RemoteUrl,
            },
            Err(ClientError::Server(ErrorReply {
                code: ErrorCode::Unsupported,
                message: "unknown request".into(),
            })),
            cx,
        );
        let repository = model.git.projects.get(&project).expect("repository");
        assert_eq!(repository.remote_url, None);
        assert!(
            repository.has_loaded(&GitAction::RemoteUrl),
            "not asked again"
        );
        assert_eq!(repository.load_error(&GitAction::RemoteUrl), None);
    });
}

#[gpui::test]
fn only_an_unsupported_upstream_stat_is_quiet(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.receive_git(
            &GitRequest {
                project,
                action: GitAction::UpstreamStat,
            },
            Err(ClientError::Server(ErrorReply {
                code: ErrorCode::BadRequest,
                message: "git failed".into(),
            })),
            cx,
        );
        let repository = model.git.projects.get(&project).expect("repository");
        assert_eq!(repository.upstream, None);
        assert!(
            repository
                .upstream_error()
                .is_some_and(|e| e.contains("git failed"))
        );
    });
}

/// Answers every Git read asked of `project` until none is left, with an
/// empty result, and returns what was asked. The summary answers with the
/// same head each time.
fn settle(
    model: &mut AppModel,
    project: ProjectId,
    requests: &std::sync::mpsc::Receiver<(u64, Work)>,
    cx: &mut Context<AppModel>,
) -> Vec<GitAction> {
    let mut seen = Vec::new();
    loop {
        let asked: Vec<_> = requests
            .try_iter()
            .filter_map(|(_, work)| match work {
                Work::Git(request) => Some(request.action),
                _ => None,
            })
            .collect();
        if asked.is_empty() {
            return seen;
        }
        for action in asked {
            let answer = match &action {
                GitAction::Summary => GitReply::Summary(Some(GitSummary {
                    branch: Some("feature".into()),
                    head: Some("abc".into()),
                    ..GitSummary::default()
                })),
                GitAction::Changes => GitReply::Changes(Vec::new()),
                GitAction::UpstreamStat => GitReply::UpstreamStat(None),
                GitAction::Branches => GitReply::Branches(Vec::new()),
                GitAction::RemoteUrl => GitReply::RemoteUrl(None),
                GitAction::PullRequest(_) => GitReply::PullRequest(None),
                other => panic!("unexpected read {other:?}"),
            };
            reply(model, project, action.clone(), answer, cx);
            seen.push(action);
        }
    }
}

#[gpui::test]
fn a_turn_end_reads_only_the_summary_and_changes_once_the_rest_is_known(cx: &mut TestAppContext) {
    let (state, project) = registered_current_project();
    let (boot, requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        model.sync_threads(window, cx);
        let pane = model.active_pane().expect("the thread's pane");

        // The first read of the screen, and the first turn's end, fill in
        // everything once.
        settle(model, project, &requests, cx);
        model.thread_turn_finished(pane, cx);
        settle(model, project, &requests, cx);

        // Later turns, with the head where it was, ask for no more.
        for _ in 0..2 {
            model.thread_turn_finished(pane, cx);
            let asked = settle(model, project, &requests, cx);
            assert_eq!(asked, [GitAction::Summary, GitAction::Changes]);
        }
    });
}
