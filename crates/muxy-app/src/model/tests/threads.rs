use super::*;
use muxy_protocol::AgentProvider;
use std::time::Duration;

#[gpui::test]
fn a_thread_pane_starts_as_a_draft_and_closing_it_keeps_the_thread(cx: &mut TestAppContext) {
    let state = AppState::bootstrap().expect("state");
    let project = state.home().id;
    let (boot, requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        let pane = model.active_pane().expect("the thread's pane");
        let thread = model.state.thread(pane).cloned().expect("a thread pane");
        assert_eq!(thread.agent, AgentProvider::Codex);
        assert_eq!(thread.session, None);

        model.sync_threads(window, cx);
        assert!(model.threads.views.contains_key(&pane));
        // Threads get a connection of their own.
        assert!(
            requests
                .try_iter()
                .any(|(_, work)| matches!(work, Work::ExtensionConnection(_)))
        );

        let session = SessionId::new(7).expect("session");
        model.thread_started(pane, session, cx);
        assert_eq!(
            model.state.thread(pane).and_then(|thread| thread.session),
            Some(session)
        );
        // The server keeps threads that panes show.
        assert!(
            model
                .state
                .session_references(ServerId::local())
                .contains(&session)
        );
        // A thread pane isn't a terminal: it has no terminal session.
        assert_eq!(model.pane_session(pane), None);
    });
    cx.run_until_parked();
    view.update(cx, |model, cx| {
        let pane = model.active_pane().expect("the thread's pane");
        model.close_pane(pane, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |model, window, cx| {
        assert!(model.state.thread_places().is_empty());
        // Closing the pane leaves the thread on the server.
        assert!(model.state.pending_discards(ServerId::local()).is_empty());
        model.sync_threads(window, cx);
        assert!(model.threads.views.is_empty());
    });
}

#[gpui::test]
fn a_new_thread_screen_lists_its_projects_changes_until_it_starts(cx: &mut TestAppContext) {
    let state = AppState::bootstrap().expect("state");
    let project = state.home().id;
    let (boot, requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        let pane = model.active_pane().expect("the thread's pane");
        model.sync_threads(window, cx);
        assert!(model.threads.thread_projects.contains(&project));
        let asked = |requests: &std::sync::mpsc::Receiver<_>| {
            requests.try_iter().any(|(_, work)| {
                matches!(work, Work::Git(request) if request.action == muxy_protocol::GitAction::Changes)
            })
        };
        assert!(asked(&requests), "the draft asks for the changes once");
        // The same screen drawn again does not ask again.
        model.sync_threads(window, cx);
        assert!(!asked(&requests));

        // Closing the draft drops the interest.
        model.close_pane(pane, cx);
        model.sync_threads(window, cx);
        assert!(model.threads.thread_projects.is_empty());
    });
}

#[gpui::test]
fn a_handed_terminal_opens_beside_its_thread_and_comes_back_to_the_same_pane(
    cx: &mut TestAppContext,
) {
    let state = AppState::bootstrap().expect("state");
    let project = state.home().id;
    let (boot, _requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, _, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Claude, cx);
        let thread_pane = model.active_pane().expect("the thread's pane");
        let thread = SessionId::new(7).expect("session");
        model.thread_started(thread_pane, thread, cx);

        let terminal = SessionId::new(8).expect("session");
        model.open_handed_terminal(
            &SessionInfo {
                project,
                id: terminal,
                directory: muxy_protocol::ServerPath(b"/tmp".to_vec()),
            },
            cx,
        );
        let terminal_pane = model.active_pane().expect("the terminal's pane");
        assert_ne!(terminal_pane, thread_pane);
        assert_eq!(model.pane_session(terminal_pane), Some(terminal));
        assert!(
            model
                .state
                .session_references(ServerId::local())
                .contains(&terminal)
        );
        // Not offered until Claude Code or Codex is seen running there.
        assert!(model.terminal_agent().is_none());
        model
            .servers
            .local
            .activity
            .snapshot
            .agents
            .push(muxy_protocol::AgentActivity {
                session: terminal,
                project,
                provider: AgentProvider::Claude,
                state: muxy_protocol::AgentState::Idle,
            });
        let (pane, _, _, session, provider) = model.terminal_agent().expect("an agent");
        assert_eq!(
            (pane, session, provider),
            (terminal_pane, terminal, AgentProvider::Claude)
        );

        // Taken back: the pane already showing the thread gets the focus.
        model.show_thread(project, thread, AgentProvider::Claude, cx);
        assert_eq!(model.active_pane(), Some(thread_pane));
        assert_eq!(model.state.thread_places().len(), 1);
        // A terminal that became a new thread gets a pane of its own.
        let new = SessionId::new(9).expect("session");
        model.show_thread(project, new, AgentProvider::Codex, cx);
        let places = model.state.thread_places();
        assert_eq!(places.len(), 2);
        assert!(places.iter().any(|place| place.thread.session == Some(new)));
    });
}

#[gpui::test]
fn continuing_a_terminal_as_a_thread_asks_first(cx: &mut TestAppContext) {
    let state = AppState::bootstrap().expect("state");
    let project = state.home().id;
    let (boot, _requests) = stub_boot(state);
    cx.update(|cx| crate::views::workspace::bind_keys(&boot.settings.keymap, cx));
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    let terminal = SessionId::new(8).expect("session");
    view.update_in(cx, |model, _, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.open_handed_terminal(
            &SessionInfo {
                project,
                id: terminal,
                directory: muxy_protocol::ServerPath(b"/tmp".to_vec()),
            },
            cx,
        );
        model
            .servers
            .local
            .activity
            .snapshot
            .agents
            .push(muxy_protocol::AgentActivity {
                session: terminal,
                project,
                provider: AgentProvider::Codex,
                state: muxy_protocol::AgentState::Idle,
            });
        model.confirm_continue_as_thread(cx);
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    view.update(cx, |model, cx| {
        // Nothing was asked of the server: the terminal is as it was.
        assert!(model.notice.is_none());
        let pane = model.active_pane().expect("the terminal's pane");
        assert_eq!(model.pane_session(pane), Some(terminal));
        model.confirm_continue_as_thread(cx);
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Continue as Thread");
    cx.run_until_parked();
    view.update(cx, |model, _| {
        // Confirmed: it went for the server's thread connection, which this
        // test has none of.
        assert!(model.notice.is_some());
    });
}

#[gpui::test]
fn thread_reading_settings_save_reach_open_threads_and_reject_bad_values(cx: &mut TestAppContext) {
    use crate::views::settings::Change;
    use muxy_app_core::settings::{LineSpacing, Settings, ThreadReadingSettings};

    let state = AppState::bootstrap().expect("state");
    let project = state.home().id;
    let (boot, _requests) = stub_boot(state);
    let (view, cx) = cx.add_window_view(|window, cx| AppModel::new(boot, window, cx));
    view.update_in(cx, |model, window, cx| {
        model.servers.local.connection = ConnectionState::Ready;
        model.new_thread(project, AgentProvider::Codex, cx);
        model.sync_threads(window, cx);
        let thread = model.threads.views.values().next().expect("a view").clone();
        // A draft knows its project and folder.
        let place = thread.read(cx).place().cloned().expect("a place");
        assert_eq!(place.project, model.state.home().name);

        model.change_preference(Change::Field("thread-font-size", "18".into()), cx);
        model.change_preference(Change::ThreadSpacing(LineSpacing::Relaxed), cx);
        model.change_preference(Change::Field("thread-max-width", "0".into()), cx);
        let look = thread.read(cx).look().clone();
        assert!((look.font_size - 18.0).abs() < 1e-3);
        assert_eq!(look.line_spacing, LineSpacing::Relaxed);
        assert!(look.max_width.abs() < 1e-3);
        let path = model.path.with_file_name("settings.toml");
        assert_eq!(Settings::load(&path).expect("saved").thread, look);

        // A value out of range changes nothing, in memory or on disk.
        model.change_preference(Change::Field("thread-font-size", "99".into()), cx);
        model.change_preference(Change::Field("thread-max-width", "50".into()), cx);
        assert_eq!(model.settings.thread, look);
        assert_eq!(Settings::load(&path).expect("saved").thread, look);

        // The keys in a thread save the new size for every thread.
        thread.update(cx, |view, cx| view.zoom_text(Some(2.0), cx));
        thread.update(cx, |view, cx| view.zoom_text(Some(1.0), cx));
    });
    cx.run_until_parked();
    view.update(cx, |model, cx| {
        // Open threads follow at once; the file waits for the keys to stop.
        assert!((model.settings.thread.font_size - 21.0).abs() < 1e-3);
        let path = model.path.with_file_name("settings.toml");
        assert!((Settings::load(&path).expect("saved").thread.font_size - 18.0).abs() < 1e-3);
        let thread = model.threads.views.values().next().expect("a view").clone();
        assert!((thread.read(cx).look().font_size - 21.0).abs() < 1e-3);
    });
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    view.update(cx, |model, cx| {
        let path = model.path.with_file_name("settings.toml");
        assert!((Settings::load(&path).expect("saved").thread.font_size - 21.0).abs() < 1e-3);
        assert!((model.settings.thread.font_size - 21.0).abs() < 1e-3);
        let thread = model.threads.views.values().next().expect("a view").clone();
        thread.update(cx, |view, cx| view.zoom_text(None, cx));
    });
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    view.update(cx, |model, _| {
        let path = model.path.with_file_name("settings.toml");
        let default = ThreadReadingSettings::DEFAULT_FONT_SIZE;
        let saved = Settings::load(&path).expect("saved").thread.font_size;
        assert!((model.settings.thread.font_size - default).abs() < 1e-3);
        assert!((saved - default).abs() < 1e-3);
    });
}
