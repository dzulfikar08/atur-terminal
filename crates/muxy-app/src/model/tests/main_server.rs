use super::servers::{entry, page, work};
use super::*;

/// With a main server in settings, this computer's server is never started
/// or connected: the window waits for the main server, then shows its Home
/// in place of this computer's, and its catalog is read without one from
/// this computer first.
#[gpui::test]
fn a_main_server_replaces_this_computers_server(cx: &mut TestAppContext) {
    let main = ServerId::new();
    let mut listed = entry(main, "linuxbox");
    listed.main = true;
    let (boot, _, remotes) = remote_boot(AppState::bootstrap().expect("state"), vec![listed]);
    assert!(boot.work.is_none(), "no worker for this computer's server");
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let (home, api) = (ProjectId::new(), ProjectId::new());
    view.update(cx, |model, cx| {
        assert!(model.local_off());
        assert_eq!(model.waiting_for_main_server(), Some(main));
        assert!(!model.project_shown(model.state.home()));
        assert_eq!(model.connection(main), ConnectionState::Connecting);

        model.connect_server(ServerId::local(), cx);
        assert_eq!(
            model.connection(ServerId::local()),
            ConnectionState::Disconnected,
            "this computer's server is never connected"
        );

        model.receive((main, 1, Update::Connected(vec![])), cx);
        model.receive(
            (main, 1, Update::Catalog(Ok(page(2, home, &[(api, "api")])))),
            cx,
        );
        assert_eq!(model.waiting_for_main_server(), None);
        assert_eq!(model.state.current_project().id, home);
        assert_eq!(model.state.main_home().id, home);
        let listed: Vec<_> = model
            .state
            .projects()
            .iter()
            .filter(|project| model.project_listed(project) && model.state.is_listed(project))
            .map(|project| project.id)
            .collect();
        assert_eq!(listed, vec![home, api]);
        assert!(!model.remote_servers_offered());
    });
    let main_work = remotes.borrow_mut().remove(&main).expect("main worker");
    assert!(
        work(&main_work)
            .iter()
            .any(|work| matches!(work, Work::Connect))
    );
}

/// A main server that logs in with a password is asked for at launch, as
/// the window has nothing else to show.
#[gpui::test]
fn a_main_server_with_a_password_asks_at_launch(cx: &mut TestAppContext) {
    let main = ServerId::new();
    let mut listed = entry(main, "linuxbox");
    listed.main = true;
    listed.password_login = true;
    let (boot, _, _) = remote_boot(AppState::bootstrap().expect("state"), vec![listed]);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, _| {
        assert!(matches!(model.overlay, Some(Overlay::Password(_))));
    });
}

fn main_boot() -> (Boot, ServerId, Remotes) {
    let main = ServerId::new();
    let mut listed = entry(main, "linuxbox");
    listed.main = true;
    let (boot, _, remotes) = remote_boot(AppState::bootstrap().expect("state"), vec![listed]);
    (boot, main, remotes)
}

/// Quitting never waits on this computer's server, which isn't running: with
/// the main server unreachable it quits at once, and a connected one is
/// flushed first.
#[gpui::test]
fn quitting_skips_this_computers_server(cx: &mut TestAppContext) {
    let (boot, main, remotes) = main_boot();
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let main_work = remotes.borrow_mut().remove(&main).expect("main worker");
    view.update(cx, |model, cx| {
        model.receive(
            (
                main,
                1,
                Update::ConnectFailed("no route to host".into(), None),
            ),
            cx,
        );
        model.quit(cx);
        assert!(
            model.quitting == Quitting::Preserve,
            "quits instead of going idle"
        );
        assert!(
            model.error.is_none(),
            "no complaint about this computer's server"
        );
    });

    let (boot, main, remotes) = main_boot();
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let main_work_second = remotes.borrow_mut().remove(&main).expect("main worker");
    view.update(cx, |model, cx| {
        model.receive((main, 1, Update::Connected(vec![])), cx);
        work(&main_work_second);
        model.quit(cx);
        assert_eq!(model.quitting, Quitting::Preserve);
        assert!(model.flushing.contains(&main));
        assert!(!model.flushing.contains(&ServerId::local()));
    });
    assert!(
        work(&main_work_second)
            .iter()
            .any(|work| matches!(work, Work::Flush))
    );
    drop(main_work);
}

/// Before the main server's Home is known, nothing opens on this computer's
/// hidden Home; Add Project and End All go to the main server.
#[gpui::test]
fn actions_go_to_the_main_server(cx: &mut TestAppContext) {
    let (boot, main, remotes) = main_boot();
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let main_work = remotes.borrow_mut().remove(&main).expect("main worker");
    view.update(cx, |model, cx| {
        model.new_tab(cx);
        assert!(
            model.state.home().tabs.is_empty(),
            "no tab on the hidden Home"
        );
        assert_eq!(model.mobile_target(), main);
    });
    cx.update(|window, cx| {
        view.update(cx, |model, cx| model.open_project_picker(window, cx));
    });
    view.update(cx, |model, cx| {
        assert_eq!(
            model.pending_remote.as_ref().map(|pending| pending.server),
            Some(main),
            "Add Project waits for the main server's folders"
        );
        model.receive((main, 1, Update::Connected(vec![])), cx);
        work(&main_work);
        model.end_all_and_quit(cx);
        assert_eq!(model.quitting, Quitting::EndAll);
    });
    assert!(
        work(&main_work)
            .iter()
            .any(|work| matches!(work, Work::EndAll(_)))
    );
}

/// An imported conversation joins the server's project that holds its
/// folder most closely, else the server's Home.
#[gpui::test]
fn imported_conversations_join_the_closest_project(cx: &mut TestAppContext) {
    use std::path::{Path, PathBuf};
    let mut state = AppState::bootstrap().expect("state");
    let server = ServerId::new();
    let home = ProjectId::new();
    state
        .apply_catalog(server, &page(2, home, &[]))
        .expect("remote catalog");
    let outer = state
        .add_project(server, PathBuf::from("/srv/code"))
        .expect("outer");
    let inner = state
        .add_project(server, PathBuf::from("/srv/code/atur"))
        .expect("inner");
    let (boot, _, _) = remote_boot(state, vec![entry(server, "box")]);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, _| {
        let none = Path::new("/nowhere");
        assert_eq!(
            model.import_project(server, Path::new("/srv/code/atur/wt/feature"), none),
            Some(inner)
        );
        assert_eq!(
            model.import_project(server, Path::new("/srv/code/other"), none),
            Some(outer)
        );
        assert_eq!(
            model.import_project(server, Path::new("/srv/code-old"), none),
            Some(home),
            "a folder name that only starts the same isn't inside"
        );
        assert_eq!(
            model.import_project(
                server,
                Path::new("/home/me/.t3/worktrees/atur/feature"),
                Path::new("/srv/code/atur")
            ),
            Some(inner),
            "a worktree elsewhere joins its project's folder"
        );
    });
}

/// An update replaces only the app: the main server is flushed, and this
/// computer's server, which isn't running, is neither asked nor waited for.
#[gpui::test]
fn updates_install_without_this_computers_server(cx: &mut TestAppContext) {
    let (boot, main, remotes) = main_boot();
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let main_work = remotes.borrow_mut().remove(&main).expect("main worker");
    view.update(cx, |model, cx| {
        model.updates.ready = Some(crate::updater::PreparedUpdate::fixture().expect("update"));
        model.receive(
            (
                main,
                1,
                Update::ServerInfo(muxy_protocol::ServerInfo::current()),
            ),
            cx,
        );
        model.receive((main, 1, Update::Connected(vec![])), cx);
        work(&main_work);
        assert_eq!(
            model
                .update_details()
                .expect("ready")
                .action
                .map(|action| action.0),
            Some(UpdateAction::ReviewApp)
        );
        assert!(model.update_versions().1.ends_with("linuxbox"));
        model.confirm_update(cx);
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Update and Restart App");
    cx.run_until_parked();
    view.update(cx, |model, cx| {
        assert_eq!(model.quitting, Quitting::Update);
        assert!(model.flushing.contains(&main));
        assert!(!model.flushing.contains(&ServerId::local()));
        model.receive((main, 1, Update::Flushed), cx);
        assert_eq!(model.quitting, Quitting::Update, "checks the update next");
    });
    cx.run_until_parked();
    // The fixture isn't a signed app, so the check refuses it.
    view.read_with(cx, |model, _| {
        assert_eq!(model.quitting, Quitting::Idle);
        assert!(
            model
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Could not prepare the update"))
        );
        assert_eq!(
            model.connection(ServerId::local()),
            ConnectionState::Disconnected
        );
    });
    assert!(
        !work(&main_work)
            .iter()
            .any(|work| matches!(work, Work::PrepareUpdate { .. }))
    );
}

/// An update that couldn't talk to the main server waits until that one is
/// updated. One that hasn't answered doesn't hold it up, as it may already
/// be too new for this app.
#[gpui::test]
fn updates_wait_for_a_main_server_they_could_not_talk_to(cx: &mut TestAppContext) {
    let (boot, main, _remotes) = main_boot();
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update(cx, |model, cx| {
        model.updates.ready = Some(crate::updater::PreparedUpdate::fixture().expect("update"));
        assert!(model.update_details().expect("ready").action.is_some());
        let mut old = muxy_protocol::ServerInfo::current();
        old.build.protocol = vec![muxy_protocol::Version(u16::MAX)];
        model.receive((main, 1, Update::ServerInfo(old)), cx);
        let details = model.update_details().expect("waiting");
        assert!(details.action.is_none());
        assert!(details.description.contains("linuxbox"));
        model.begin_update(cx);
        assert_eq!(model.quitting, Quitting::Idle);
        assert!(model.updates.ready.is_some());
    });
}
