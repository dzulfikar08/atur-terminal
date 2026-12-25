//! Agent thread panes: their views, and one connection per server that
//! carries their threads.

use std::collections::{HashMap, HashSet};

use gpui::{AppContext, Context, Entity, Focusable, Window};
use muxy_app_core::{PaneId, ServerId, ThreadPane};
use muxy_client::Client;
use muxy_protocol::{AgentOption, AgentProvider, SessionId};
use muxy_ui::icon::Icon;
use muxy_ui::picker::{Picker, PickerConfig, PickerEvent, PickerItem, PickerRow, PickerStatus};
use muxy_ui::tr;

use super::AppModel;
use crate::opener::FolderOpener;
use crate::views::overlays::Overlay;
use crate::views::thread::{
    Changes, DraftPlace, Place, RepoState, THREAD_AGENTS, ThreadView, ThreadViewEvent,
    WorktreePlan, provider_name,
};

#[derive(Default)]
pub(crate) struct Threads {
    pub(crate) views: HashMap<PaneId, Entity<ThreadView>>,
    subscriptions: HashMap<PaneId, gpui::Subscription>,
    /// Each server's connection for threads, apart from the app's main one
    /// so a long history never holds up terminals.
    pub(super) clients: HashMap<ServerId, Client>,
    /// Connections being opened, by server and connection generation.
    opening: HashSet<(ServerId, u64)>,
    /// The agents each server offers, as last listed.
    agents: HashMap<ServerId, Vec<AgentOption>>,
    /// When each server's agents were last asked for again.
    agents_asked: HashMap<ServerId, std::time::Instant>,
    /// Why a server's connection could not be opened, and when.
    failures: HashMap<ServerId, (String, std::time::Instant)>,
    /// What the Threads sidebar lists.
    pub(crate) list: super::thread_list::ThreadList,
    /// The write of the reading text size, waiting for the keys to stop.
    reading_save: Option<gpui::Task<()>>,
    /// The projects whose repository a thread screen shows (the branch, the
    /// changes, "Create PR"): those of new-thread screens and of the threads
    /// of the current project. Git keeps those fresh while a screen is open.
    pub(super) thread_projects: HashSet<muxy_app_core::ProjectId>,
    /// The apps a folder opens in, once looked for: detection can take a
    /// while, so it runs off the interface's thread.
    folder_openers: Option<Vec<FolderOpener>>,
    looking_for_openers: bool,
    /// Text a draft carries into the draft that replaces it, by the pane
    /// that is to show it.
    carried: HashMap<PaneId, crate::views::thread::Carry>,
}

/// How long after the last text size key the setting is written to disk.
const READING_SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

const CONTINUE_TITLE: &str = muxy_ui::l10n::tr_key!("Continue as Agent Thread?");
const CONTINUE_ACTION: &str = muxy_ui::l10n::tr_key!("Continue as Thread");

/// How long after a failed connection the next one is tried.
const RETRY: std::time::Duration = std::time::Duration::from_secs(10);
/// The least time between two listings of a server's agents.
const AGENTS_AGAIN: std::time::Duration = std::time::Duration::from_secs(20);

/// The agent picker of a new thread.
pub(crate) struct AgentPicker {
    pub(crate) project: muxy_app_core::ProjectId,
    pub(crate) server: ServerId,
    pub(crate) picker: Entity<Picker>,
}

impl AppModel {
    /// Keeps a view for every thread pane, and hands each the connection of
    /// its server.
    pub(crate) fn sync_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let places = self.state.thread_places();
        let panes: HashSet<PaneId> = places.iter().map(|place| place.pane).collect();
        self.threads.views.retain(|pane, _| panes.contains(pane));
        self.threads
            .subscriptions
            .retain(|pane, _| panes.contains(pane));
        let mut wanted: HashSet<ServerId> = self.thread_list_servers();
        for place in places {
            wanted.insert(place.server);
            if !self.threads.views.contains_key(&place.pane) {
                let (theme, metrics) = (self.theme.clone(), self.metrics);
                let view = cx.new(|cx| {
                    ThreadView::new(
                        place.server,
                        place.project,
                        &place.directory,
                        place.thread.clone(),
                        theme,
                        metrics,
                        cx,
                    )
                });
                let pane = place.pane;
                if let Some(carry) = self.threads.carried.remove(&pane) {
                    view.update(cx, |view, cx| view.restore(carry, window, cx));
                }
                let subscription = cx.subscribe_in(
                    &view,
                    window,
                    move |model, _, event: &ThreadViewEvent, window, cx| {
                        model.thread_event(pane, event, window, cx);
                    },
                );
                self.threads.subscriptions.insert(pane, subscription);
                self.threads.views.insert(pane, view);
            }
        }
        for server in &wanted {
            let due = self
                .threads
                .failures
                .get(server)
                .is_none_or(|(_, at)| at.elapsed() >= RETRY);
            if due && self.ready(*server) && !self.threads.clients.contains_key(server) {
                self.thread_connection(*server, cx);
            }
        }
        self.sync_thread_titles(cx);
        self.sync_thread_list(cx);
        self.sync_draft_changes(cx);
        self.push_thread_settings(cx);
    }

    /// Notes which projects have a new-thread screen or a thread of the
    /// current project, and asks Git for what those that were never listed
    /// show: the changes, the branches, the commits against the upstream and
    /// the origin's URL. Nothing else lists them unless the changes picker
    /// is open. A thread in a worktree counts as the worktree's project.
    fn sync_draft_changes(&mut self, cx: &mut Context<Self>) {
        let current = self.state.current_project().id;
        let projects: HashSet<_> = self
            .threads
            .views
            .values()
            .map(|view| view.read(cx))
            .filter(|view| view.is_draft() || view.project() == current)
            .map(|view| git_project_for(self.state.projects(), view.project(), view.directory()))
            .collect();
        for project in &projects {
            let wanted = [
                muxy_protocol::GitAction::Changes,
                muxy_protocol::GitAction::UpstreamStat,
                muxy_protocol::GitAction::Branches,
                muxy_protocol::GitAction::RemoteUrl,
            ];
            let missing: Vec<_> = wanted
                .into_iter()
                .filter(|action| {
                    !self
                        .git
                        .projects
                        .get(project)
                        .is_some_and(|repository| repository.has_loaded(action))
                })
                .collect();
            if !missing.is_empty() {
                self.queue_git_refresh(*project, missing, cx);
            }
        }
        if !projects.is_empty() {
            self.look_for_folder_openers(cx);
        }
        self.threads.thread_projects = projects;
    }

    /// Looks for the editors installed here, once.
    fn look_for_folder_openers(&mut self, cx: &mut Context<Self>) {
        if self.threads.folder_openers.is_some() || self.threads.looking_for_openers {
            return;
        }
        let Ok(found) = crate::opener::submit(crate::opener::folder_openers) else {
            self.threads.folder_openers = Some(Vec::new());
            return;
        };
        self.threads.looking_for_openers = true;
        cx.spawn(async move |model, cx| {
            let openers = found.recv().await.unwrap_or_default();
            let _ = model.update(cx, |model, cx| {
                model.threads.looking_for_openers = false;
                model.threads.folder_openers = Some(openers);
                model.push_thread_settings(cx);
            });
        })
        .detach();
    }

    /// Gives each thread pane its server's connection, its agent's models
    /// and the theme.
    pub(super) fn push_thread_settings(&self, cx: &mut Context<Self>) {
        let (theme, metrics) = (self.theme.clone(), self.metrics);
        for view in self.threads.views.values() {
            let (server, agent) = {
                let view = view.read(cx);
                (view.server, view.config.agent)
            };
            let option = self
                .threads
                .agents
                .get(&server)
                .and_then(|agents| agents.iter().find(|option| option.provider == agent));
            let models = option.map_or_default(|option| option.models.clone());
            let commands = option.map_or_default(|option| option.commands.clone());
            let plan = option.is_some_and(|option| option.plan);
            let client = self
                .threads
                .clients
                .get(&server)
                .filter(|_| self.ready(server))
                .cloned();
            let failure = self
                .threads
                .failures
                .get(&server)
                .map(|(error, _)| error.clone());
            let place = self.thread_place(view, cx);
            view.update(cx, |view, cx| {
                view.set_client(client, failure, cx);
                view.set_models(models, cx);
                view.set_plan_supported(plan, cx);
                view.set_agent_commands(commands);
                view.set_theme(&theme, metrics, cx);
                view.set_look(&self.settings.thread, cx);
                view.set_place(place, cx);
            });
        }
    }

    /// The project, folder and branch a thread runs in, for the thread's
    /// header and its new-thread view.
    fn thread_place(&self, view: &Entity<ThreadView>, cx: &Context<Self>) -> Option<Place> {
        let (server, project, directory, local) = {
            let view = view.read(cx);
            (
                view.server,
                view.project(),
                view.directory().to_path_buf(),
                view.server.is_local(),
            )
        };
        let name = self
            .state
            .projects()
            .iter()
            .find(|candidate| candidate.id == project)?
            .name
            .clone();
        let git_project = git_project_for(self.state.projects(), project, &directory);
        let repository = self.git.projects.get(&git_project);
        let mut place = compose_place(
            &name,
            &directory,
            local,
            self.server_name(server),
            home_dir_of(local).as_deref(),
            repository.and_then(|repository| repository.summary.as_ref()?.branch.clone()),
            // Changes are only known once something has listed them.
            repository
                .filter(|repository| repository.has_loaded(&muxy_protocol::GitAction::Changes))
                .map(|repository| repository.files.as_slice()),
        );
        place.git_project = Some(git_project);
        place.draft = self.draft_place(git_project, server, repository);
        Some(place)
    }

    /// What a new thread's screen offers of `project`: its repository, the
    /// worktree it would make, and the apps its folder opens in.
    fn draft_place(
        &self,
        project: muxy_app_core::ProjectId,
        server: ServerId,
        repository: Option<&super::git::Repository>,
    ) -> Option<DraftPlace> {
        let record = self.state.project(project)?;
        let root = record.parent_id.unwrap_or(record.id);
        let top = self.state.project(root).unwrap_or(record);
        let repo = repository.and_then(|repository| {
            let summary = repository.summary.as_ref()?;
            Some(RepoState {
                branches: repository.branches.clone(),
                tracking: summary.upstream.clone(),
                ahead: summary.ahead,
                uncommitted: summary.changed,
                vs_upstream: repository.upstream.clone(),
                upstream_error: repository.upstream_error().cloned(),
                remote_url: repository.remote_url.clone(),
            })
        });
        // Another computer's folders are named from its own home, which is
        // not known until its catalog lists it.
        let home = self.remote_home(server).map(std::path::Path::to_path_buf);
        let worktree = (top.status() != muxy_app_core::ProjectStatus::Missing
            && (server.is_local() || home.is_some()))
        .then(|| WorktreePlan {
            settings: muxy_app_core::settings::WorktreeSettings {
                default_location: self.settings.worktrees.default_location.clone(),
                ..Default::default()
            },
            location: self
                .settings
                .worktrees
                .projects
                .get(&root)
                .cloned()
                .unwrap_or_default(),
            project_name: top.name.clone(),
            project_directory: top.directory.clone(),
            home,
        });
        Some(DraftPlace {
            root,
            is_home: record.home,
            repo,
            worktree,
            worktrees: self
                .state
                .projects()
                .iter()
                .filter(|candidate| candidate.parent_id == Some(root))
                .map(|candidate| candidate.id)
                .collect(),
            openers: self.folder_openers_for(server),
            opener: self.appearance.folder_opener.clone(),
        })
    }

    /// The apps `server`'s project folders open in: any installed editor or
    /// the file manager here; for another computer, the editors that reach it
    /// over SSH, when the server is reached that way.
    fn folder_openers_for(&self, server: ServerId) -> Vec<FolderOpener> {
        let found = self.threads.folder_openers.as_deref().unwrap_or_default();
        if server.is_local() {
            return found.to_vec();
        }
        if self.remote_ssh_host(server).is_none() {
            return Vec::new();
        }
        found
            .iter()
            .filter(|opener| opener.remote_scheme.is_some())
            .cloned()
            .collect()
    }

    /// The name an editor's Remote-SSH reaches `server` by.
    fn remote_ssh_host(&self, server: ServerId) -> Option<String> {
        let entry = self.settings.server(server)?;
        if entry.ssh_command.is_some() {
            return None;
        }
        crate::opener::ssh_host(&entry.ssh)
    }

    /// Gives every thread the text size a thread's keys changed and saves it
    /// once the keys have been quiet for a moment: holding a key repeats
    /// faster than the file should be written.
    fn save_thread_reading(
        &mut self,
        look: muxy_app_core::settings::ThreadReadingSettings,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = look.validate() {
            self.fail(error.to_string(), cx);
            return;
        }
        self.settings.thread = look;
        self.push_thread_settings(cx);
        self.sync_preferences(cx);
        self.threads.reading_save = Some(cx.spawn(async move |model, cx| {
            cx.background_executor().timer(READING_SAVE_DELAY).await;
            let _ = model.update(cx, Self::flush_thread_reading);
        }));
    }

    /// Writes the text size now when a write is waiting.
    pub(super) fn flush_thread_reading(&mut self, cx: &mut Context<Self>) {
        if self.threads.reading_save.take().is_none() {
            return;
        }
        let path = self.path.with_file_name("settings.toml");
        if let Err(error) = self.settings.save_thread(&path) {
            self.fail(error.to_string(), cx);
        }
    }

    /// Lists `server`'s agents again, unless it was just listed.
    fn relist_agents(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if self
            .threads
            .agents_asked
            .get(&server)
            .is_some_and(|at| at.elapsed() < AGENTS_AGAIN)
        {
            return;
        }
        let Some(client) = self
            .threads
            .clients
            .get(&server)
            .filter(|_| self.ready(server))
            .cloned()
        else {
            return;
        };
        self.threads
            .agents_asked
            .insert(server, std::time::Instant::now());
        let task = cx.background_spawn(async move { client.list_agents() });
        cx.spawn(async move |model, cx| {
            let agents = task.await;
            let _ = model.update(cx, |model, cx| {
                if let Ok(agents) = agents {
                    model.threads.agents.insert(server, agents);
                    model.update_agent_picker(cx);
                    model.push_thread_settings(cx);
                }
            });
        })
        .detach();
    }

    /// Names each thread pane after its thread, which tabs show.
    fn sync_thread_titles(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for (pane, view) in &self.threads.views {
            let Some(title) = view.read(cx).known_title() else {
                continue;
            };
            let current = self
                .state
                .projects()
                .iter()
                .flat_map(|project| &project.tabs)
                .flat_map(|tab| &tab.panes)
                .find(|candidate| candidate.id == *pane)
                .map(|candidate| candidate.title.as_str());
            if current.is_some_and(|current| current != title)
                && self.state.set_pane_title(*pane, title).is_ok()
            {
                changed = true;
            }
        }
        if changed {
            self.save(cx);
        }
    }

    /// Opens `server`'s connection for threads.
    pub(super) fn thread_connection(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let generation = self.generation(server);
        if self.threads.opening.contains(&(server, generation)) {
            return;
        }
        let (sender, receiver) = async_channel::bounded(1);
        if !self.send(server, crate::boot::Work::ExtensionConnection(sender), cx) {
            return;
        }
        self.threads.opening.insert((server, generation));
        cx.spawn(async move |model, cx| {
            let connected = receiver.recv().await;
            let client = model
                .update(cx, |model, cx| {
                    model.threads.opening.remove(&(server, generation));
                    let client = match connected {
                        Ok(Ok(client)) => client,
                        Ok(Err(error)) => {
                            model.thread_connection_failed(server, error, cx);
                            return None;
                        }
                        Err(_) => {
                            let error = tr!("The connection for threads closed.").to_string();
                            model.thread_connection_failed(server, error, cx);
                            return None;
                        }
                    };
                    if model.generation(server) != generation || !model.ready(server) {
                        client.disconnect();
                        return None;
                    }
                    model.threads.failures.remove(&server);
                    if let Some(old) = model.threads.clients.insert(server, client.clone()) {
                        old.disconnect();
                    }
                    cx.notify();
                    Some(client)
                })
                .ok()
                .flatten();
            let Some(client) = client else {
                return;
            };
            // Its agents, for the picker, and its end.
            let agents = {
                let client = client.clone();
                cx.background_spawn(async move { client.list_agents() })
                    .await
            };
            let _ = model.update(cx, |model, cx| {
                if let Ok(agents) = agents {
                    model.threads.agents.insert(server, agents);
                    model.update_agent_picker(cx);
                }
            });
            let Some(events) = client.events() else {
                return;
            };
            // Waits on its own thread: the connection lasts as long as the app.
            let (ended, end) = async_channel::bounded::<()>(1);
            let watching = std::thread::Builder::new()
                .name("thread-connection".into())
                .spawn(move || {
                    for event in events {
                        if matches!(event, muxy_client::ClientEvent::Disconnected) {
                            break;
                        }
                    }
                    let _ = ended.send_blocking(());
                });
            if watching.is_err() {
                return;
            }
            let _ = end.recv().await;
            let _ = model.update(cx, |model, cx| {
                if model
                    .threads
                    .clients
                    .get(&server)
                    .is_some_and(|current| current.same_connection(&client))
                {
                    model.threads.clients.remove(&server);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Remembers why `server`'s connection failed, and draws again when the
    /// next try is due, so an idle window retries too.
    fn thread_connection_failed(
        &mut self,
        server: ServerId,
        error: String,
        cx: &mut Context<Self>,
    ) {
        self.threads
            .failures
            .insert(server, (error, std::time::Instant::now()));
        cx.spawn(async move |model, cx| {
            cx.background_executor().timer(RETRY).await;
            let _ = model.update(cx, |_, cx| cx.notify());
        })
        .detach();
        cx.notify();
    }

    /// Opens a file a thread names with the editor the settings choose, at
    /// `line` when it goes there, and never with the default application. Files of another computer's server can't be opened from here.
    fn open_thread_file(
        &mut self,
        pane: PaneId,
        path: std::path::PathBuf,
        line: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.threads.views.get(&pane) else {
            return;
        };
        let server = view.read(cx).server;
        if !server.is_local() {
            self.fail(
                tr!("Files on another computer can't be opened in an editor here.").to_string(),
                cx,
            );
            return;
        }
        if !is_openable_path(&path) {
            self.fail(
                tr!("That file can't be opened in an editor.").to_string(),
                cx,
            );
            return;
        }
        let Some(context) = self.opener_context(pane) else {
            return;
        };
        let target = muxy_app_core::opener::Target::File(muxy_app_core::opener::FileLocation {
            path,
            line,
            column: None,
        });
        self.open_linked_target(context, target, cx);
    }

    fn thread_event(
        &mut self,
        pane: PaneId,
        event: &ThreadViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ThreadViewEvent::Started(session) => self.thread_started(pane, *session, cx),
            ThreadViewEvent::OpenedInTerminal(terminal) => {
                self.open_handed_terminal(terminal, cx);
            }
            ThreadViewEvent::Forked(thread) => self.show_forked_thread(pane, thread, cx),
            ThreadViewEvent::ShowThread(session) => self.show_related_thread(pane, *session, cx),
            ThreadViewEvent::OpenLink(url) => self.open_externally(url.clone(), None, cx),
            ThreadViewEvent::OpenFile { path, line } => {
                self.open_thread_file(pane, path.clone(), *line, cx);
            }
            ThreadViewEvent::RevealFolder => {
                if let Some(view) = self.threads.views.get(&pane) {
                    let view = view.read(cx);
                    if view.server.is_local() {
                        cx.reveal_path(view.directory());
                    }
                }
            }
            ThreadViewEvent::OpenIn(id) => self.open_thread_folder(pane, id, cx),
            ThreadViewEvent::StartWithoutProject => self.start_thread_without_project(pane, cx),
            ThreadViewEvent::GitChanged => self.thread_git_changed(pane, cx),
            ThreadViewEvent::TurnFinished => self.thread_turn_finished(pane, cx),
            ThreadViewEvent::Relocated(directory) => {
                self.thread_relocated(pane, directory.clone(), cx);
            }
            ThreadViewEvent::ModelsWanted => {
                if let Some(server) = self
                    .threads
                    .views
                    .get(&pane)
                    .map(|view| view.read(cx).server)
                {
                    self.relist_agents(server, cx);
                }
            }
            ThreadViewEvent::Reading(look) => self.save_thread_reading(look.clone(), cx),
            ThreadViewEvent::Focus => {
                if self.overlay.is_none() && self.close_prompt.is_none() {
                    self.focus_pane(pane, cx);
                    // A click on one of its fields keeps that field focused.
                    if let Some(view) = self.threads.views.get(&pane)
                        && !view.read(cx).field_focused(window, cx)
                    {
                        view.read(cx).input_focus(cx).focus(window, cx);
                    }
                    self.focus_requested = false;
                }
            }
        }
    }

    /// Shows the thread a fork of the one in `pane` started, in a pane of
    /// the same project.
    fn show_forked_thread(
        &mut self,
        pane: PaneId,
        thread: &muxy_protocol::SessionInfo,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.threads.views.get(&pane) else {
            return;
        };
        let (project, agent) = {
            let view = view.read(cx);
            (view.project(), view.config.agent)
        };
        self.show_thread(project, thread.id, agent, cx);
    }

    /// Opens the folder of a new thread in the app `id` names, and keeps
    /// that app as the one Open in uses next. For another computer's folder
    /// the editor opens it over SSH.
    fn open_thread_folder(&mut self, pane: PaneId, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.threads.views.get(&pane) else {
            return;
        };
        let (server, directory) = {
            let view = view.read(cx);
            (view.server, view.directory().to_path_buf())
        };
        let job: Box<dyn FnOnce() -> std::io::Result<()> + Send> = if server.is_local() {
            let id = id.to_owned();
            Box::new(move || crate::opener::open_folder(&id, &directory))
        } else {
            let scheme = self
                .threads
                .folder_openers
                .iter()
                .flatten()
                .find(|opener| opener.id == id)
                .and_then(|opener| opener.remote_scheme);
            let (Some(scheme), Some(host)) = (scheme, self.remote_ssh_host(server)) else {
                self.fail(tr!("That folder can't be opened remotely.").to_string(), cx);
                return;
            };
            Box::new(move || crate::opener::open_remote_folder(scheme, &host, &directory))
        };
        if self.appearance.folder_opener.as_deref() != Some(id) {
            self.appearance.folder_opener = Some(id.to_owned());
            self.save_appearance(cx);
            self.push_thread_settings(cx);
        }
        match crate::opener::submit(job) {
            Ok(result) => cx
                .spawn(async move |model, cx| {
                    if let Ok(Err(error)) = result.recv().await {
                        let _ = model.update(cx, |model, cx| {
                            model.fail(
                                tr!("Could not open folder: %@", error.to_string()).to_string(),
                                cx,
                            );
                        });
                    }
                })
                .detach(),
            Err(error) => self.fail(
                tr!("Could not open folder: %@", error.to_string()).to_string(),
                cx,
            ),
        }
    }

    /// Moves a new thread to its computer's Home project, the nearest to no
    /// project at all: a new draft opens there with the same choices and
    /// text, and this one closes.
    pub(crate) fn start_thread_without_project(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(view) = self.threads.views.get(&pane) else {
            return;
        };
        let (server, project, config, carry) = {
            let view = view.read(cx);
            (
                view.server,
                view.project(),
                view.config.clone(),
                view.carry(cx),
            )
        };
        let Some(home) = self.state.server_home(server).map(|home| home.id) else {
            self.show_toast(
                tr!("Couldn't start without a project").to_string(),
                Some(tr!("This computer has no Home project yet.").to_string()),
                cx,
            );
            return;
        };
        if home == project {
            return;
        }
        let thread = ThreadPane {
            session: None,
            directory: None,
            ..config
        };
        if self.open_draft(home, thread, Some(carry), cx) {
            self.close_pane(pane, cx);
        }
    }

    /// Reads a thread's repository again after a turn: the summary and the
    /// changes. The branches, the origin's URL and the commits against the
    /// upstream are read only when never read; a new head brings the latter
    /// through the summary's reply.
    pub(crate) fn thread_turn_finished(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(project) = self.thread_git_project(pane, cx) else {
            return;
        };
        let mut actions = vec![
            muxy_protocol::GitAction::Summary,
            muxy_protocol::GitAction::Changes,
        ];
        actions.extend(
            [
                muxy_protocol::GitAction::Branches,
                muxy_protocol::GitAction::RemoteUrl,
                muxy_protocol::GitAction::UpstreamStat,
            ]
            .into_iter()
            .filter(|action| {
                !self
                    .git
                    .projects
                    .get(&project)
                    .is_some_and(|repository| repository.has_loaded(action))
            }),
        );
        self.queue_git_refresh(project, actions, cx);
    }

    fn thread_git_project(
        &self,
        pane: PaneId,
        cx: &Context<Self>,
    ) -> Option<muxy_app_core::ProjectId> {
        self.threads.views.get(&pane).map(|view| {
            let view = view.read(cx);
            git_project_for(self.state.projects(), view.project(), view.directory())
        })
    }

    /// Reads a new thread's repository again after its screen changed it.
    fn thread_git_changed(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(project) = self.thread_git_project(pane, cx) else {
            return;
        };
        self.queue_git_refresh(
            project,
            vec![
                muxy_protocol::GitAction::Summary,
                muxy_protocol::GitAction::Branches,
                muxy_protocol::GitAction::Changes,
                muxy_protocol::GitAction::UpstreamStat,
                muxy_protocol::GitAction::RemoteUrl,
            ],
            cx,
        );
    }

    /// Keeps the worktree a thread started in as its folder, and has the
    /// server's catalog list the new worktree.
    pub(crate) fn thread_relocated(
        &mut self,
        pane: PaneId,
        directory: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let previous = self.state.clone();
        if let Err(error) = self.state.set_thread_directory(pane, directory) {
            self.fail(error.to_string(), cx);
            return;
        }
        if !self.save(cx) {
            self.state = previous;
        }
        if let Some(server) = self.state.pane_server(pane) {
            self.refresh_catalog(server, cx);
        }
    }

    /// Saves the thread a draft pane started, so the pane shows it from now
    /// on, also after a restart.
    pub(crate) fn thread_started(
        &mut self,
        pane: PaneId,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        let previous = self.state.clone();
        if let Err(error) = self.state.set_thread_session(pane, session) {
            self.fail(error.to_string(), cx);
            return;
        }
        if !self.save(cx) {
            self.state = previous;
        }
        self.sync_references(cx);
    }

    /// Focuses the active pane's composer, if the active pane is a thread.
    pub(crate) fn focus_active_thread(&self, window: &mut Window, cx: &mut gpui::App) -> bool {
        let Some(view) = self
            .active_pane()
            .and_then(|pane| self.threads.views.get(&pane))
        else {
            return false;
        };
        let input = view.read(cx).input_focus(cx);
        if !input.contains_focused(window, cx) {
            input.focus(window, cx);
        }
        true
    }

    /// Opens a draft thread pane for `agent` in `project`.
    pub(crate) fn new_thread(
        &mut self,
        project: muxy_app_core::ProjectId,
        agent: AgentProvider,
        cx: &mut Context<Self>,
    ) {
        self.open_draft(project, ThreadPane::new(agent), None, cx);
    }

    /// Opens a draft thread pane with `thread`'s choices in `project`, its
    /// message box holding `text`. Returns whether it opened.
    fn open_draft(
        &mut self,
        project: muxy_app_core::ProjectId,
        thread: ThreadPane,
        carry: Option<crate::views::thread::Carry>,
        cx: &mut Context<Self>,
    ) -> bool {
        let previous = self.state.clone();
        let pane = match self.state.open_thread(project, thread) {
            Ok((_, pane)) => pane,
            Err(error) => {
                self.fail(error.to_string(), cx);
                return false;
            }
        };
        if !self.save(cx) {
            self.state = previous;
            return false;
        }
        if let Some(carry) = carry.filter(|carry| !carry.is_empty()) {
            self.threads.carried.insert(pane, carry);
        }
        self.focus_requested = true;
        self.sync_visible(cx);
        cx.notify();
        true
    }

    /// Opens a pane for a thread that already exists.
    pub(crate) fn open_thread_session(
        &mut self,
        project: muxy_app_core::ProjectId,
        session: SessionId,
        agent: AgentProvider,
        cx: &mut Context<Self>,
    ) {
        let previous = self.state.clone();
        let mut thread = ThreadPane::new(agent);
        thread.session = Some(session);
        if let Err(error) = self.state.open_thread(project, thread) {
            self.fail(error.to_string(), cx);
            return;
        }
        if !self.save(cx) {
            self.state = previous;
            return;
        }
        self.dismiss_overlay(cx);
        self.focus_requested = true;
        self.sync_references(cx);
        self.sync_visible(cx);
    }

    /// Opens the terminal a thread was handed to in a new tab of its project.
    pub(crate) fn open_handed_terminal(
        &mut self,
        terminal: &muxy_protocol::SessionInfo,
        cx: &mut Context<Self>,
    ) {
        let previous = self.state.clone();
        let opened = self
            .state
            .open_terminal_tab(terminal.project)
            .and_then(|_| {
                let pane = self.state.window().active_pane.ok_or_else(|| {
                    muxy_app_core::AppError::InvalidState("new terminal has no pane".into())
                })?;
                self.state.set_pane_session(pane, Some(terminal.id))
            });
        if let Err(error) = opened {
            self.state = previous;
            self.fail(error.to_string(), cx);
            return;
        }
        if !self.save(cx) {
            self.state = previous;
            return;
        }
        self.focus_requested = true;
        self.sync_references(cx);
        self.sync_visible(cx);
    }

    /// The agent running in the active terminal pane that a thread can
    /// continue (Claude Code or Codex), with the pane, its project, server
    /// and session.
    pub(crate) fn terminal_agent(
        &self,
    ) -> Option<(
        PaneId,
        muxy_app_core::ProjectId,
        ServerId,
        SessionId,
        AgentProvider,
    )> {
        let pane = self.active_pane()?;
        let session = self.pane_session(pane)?;
        let server = self.state.pane_server(pane)?;
        let provider = self
            .servers
            .get(server)?
            .activity
            .snapshot
            .agents
            .iter()
            .find(|agent| agent.session == session)
            .map(|agent| agent.provider)
            .filter(|provider| matches!(provider, AgentProvider::Claude | AgentProvider::Codex))?;
        let project = self
            .state
            .projects()
            .iter()
            .find(|project| {
                project
                    .tabs
                    .iter()
                    .any(|tab| tab.panes.iter().any(|candidate| candidate.id == pane))
            })?
            .id;
        Some((pane, project, server, session, provider))
    }

    /// Asks before continuing the active terminal's agent as a thread, which
    /// ends the terminal.
    pub(crate) fn confirm_continue_as_thread(&mut self, cx: &mut Context<Self>) {
        let Some((_, project, server, session, provider)) = self.terminal_agent() else {
            return;
        };
        self.confirm(
            CONTINUE_TITLE,
            tr!(
                "%@ goes on in an agent thread, and this terminal ends.",
                provider_name(provider)
            )
            .to_string(),
            CONTINUE_ACTION,
            cx,
            move |model, cx| model.continue_as_thread(project, server, session, provider, cx),
        );
    }

    /// Continues a terminal's agent as a thread: the server ends the
    /// terminal, whose pane closes, and the thread opens in a pane (the one
    /// already showing it, for a thread's own terminal).
    pub(crate) fn continue_as_thread(
        &mut self,
        project: muxy_app_core::ProjectId,
        server: ServerId,
        session: SessionId,
        provider: AgentProvider,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.threads.clients.get(&server).cloned() else {
            if self.ready(server) {
                self.thread_connection(server, cx);
            }
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("Connecting to the server… Try again in a moment.").to_string()),
                cx,
            );
            return;
        };
        let task = cx.background_spawn(async move { client.thread_from_terminal(session) });
        cx.spawn(async move |model, cx| {
            let continued = task.await;
            let _ = model.update(cx, |model, cx| match continued {
                Ok(thread) => model.show_thread(project, thread.id, provider, cx),
                Err(error) => model.show_toast(
                    tr!("Couldn't continue as a thread").to_string(),
                    Some(error.to_string()),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// Focuses the pane that shows `session`, or opens one for it.
    pub(crate) fn show_thread(
        &mut self,
        project: muxy_app_core::ProjectId,
        session: SessionId,
        agent: AgentProvider,
        cx: &mut Context<Self>,
    ) {
        let shown = self
            .state
            .thread_places()
            .into_iter()
            .find(|place| place.thread.session == Some(session));
        match shown {
            Some(place) => {
                if self.state.focus_pane(place.pane).is_ok() {
                    self.focus_requested = true;
                    self.changed(cx);
                }
            }
            None => self.open_thread_session(project, session, agent, cx),
        }
    }

    /// Asks which agent a new thread runs.
    pub(crate) fn open_agent_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.state.current_project();
        if project.status() == muxy_app_core::ProjectStatus::Missing {
            return;
        }
        let (project, server) = (project.id, project.server_id);
        if !self.ready(server) {
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("%@ isn't connected.", &self.server_label(server)).to_string()),
                cx,
            );
            return;
        }
        if !self.threads.clients.contains_key(&server) {
            self.thread_connection(server, cx);
        }
        let picker = cx.new(|cx| {
            Picker::new(
                PickerConfig::new("agent-threads", tr!("Choose an agent…")),
                self.theme.clone(),
                self.metrics,
                cx,
            )
        });
        picker.focus_handle(cx).focus(window, cx);
        self.overlay_subscription =
            Some(cx.subscribe(&picker, |model, _, event, cx| match event {
                PickerEvent::Confirmed(selection) => {
                    let Some(Overlay::ThreadAgents(picker)) = &model.overlay else {
                        return;
                    };
                    let project = picker.project;
                    let agent = THREAD_AGENTS
                        .into_iter()
                        .find(|agent| provider_name(*agent) == selection.id.as_ref());
                    let Some(agent) = agent else {
                        return;
                    };
                    let server = picker.server;
                    let unavailable = model.threads.agents.get(&server).and_then(|agents| {
                        agents
                            .iter()
                            .find(|option| option.provider == agent && !option.available)
                            .map(|option| option.reason.clone().unwrap_or_default())
                    });
                    model.dismiss_overlay(cx);
                    if let Some(reason) = unavailable {
                        model.show_toast(
                            tr!("%@ can't start", provider_name(agent)).to_string(),
                            (!reason.is_empty()).then_some(reason),
                            cx,
                        );
                        return;
                    }
                    model.new_thread(project, agent, cx);
                }
                PickerEvent::Dismissed => model.dismiss_overlay(cx),
                PickerEvent::QueryChanged { .. } => model.update_agent_picker(cx),
                _ => {}
            }));
        self.overlay = Some(Overlay::ThreadAgents(AgentPicker {
            project,
            server,
            picker,
        }));
        self.update_agent_picker(cx);
    }

    fn update_agent_picker(&self, cx: &mut Context<Self>) {
        let Some(Overlay::ThreadAgents(picker)) = &self.overlay else {
            return;
        };
        let query = picker.picker.read(cx).query().to_lowercase();
        let listed = self.threads.agents.get(&picker.server);
        let items: Vec<_> = THREAD_AGENTS
            .into_iter()
            .filter(|agent| provider_name(*agent).to_lowercase().contains(&query))
            .filter_map(|agent| {
                let option =
                    listed.and_then(|agents| agents.iter().find(|option| option.provider == agent));
                // A server that doesn't offer it at all is left out.
                if listed.is_some() && option.is_none() {
                    return None;
                }
                let mut row = PickerRow::new(provider_name(agent), provider_name(agent));
                row.leading = Some(muxy_ui::picker::PickerLeading::Icon(Icon::Sparkles));
                if let Some(option) = option.filter(|option| !option.available) {
                    row.detail = Some(
                        option
                            .reason
                            .clone()
                            .unwrap_or_else(|| tr!("Not available").to_string())
                            .into(),
                    );
                }
                Some(PickerItem::Row(row))
            })
            .collect();
        let status = if items.is_empty() {
            PickerStatus::Empty(tr!("No matching agents"))
        } else {
            PickerStatus::Ready
        };
        picker.picker.update(cx, |picker, cx| {
            picker.set_items(items, cx);
            picker.set_status(status, cx);
        });
    }
}

/// Whether a path a thread's diff names may be handed to an editor: not
/// empty, and without a `..` that could leave the thread's folder. Absolute
/// paths pass, as Claude Code reports its files that way.
pub(crate) fn is_openable_path(path: &std::path::Path) -> bool {
    !path.as_os_str().is_empty()
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

#[cfg(test)]
mod openable_path_tests {
    use std::path::Path;

    use super::is_openable_path;

    #[test]
    fn empty_and_parent_paths_are_refused() {
        assert!(!is_openable_path(Path::new("")));
        assert!(!is_openable_path(Path::new("/work/../etc/passwd")));
        assert!(!is_openable_path(Path::new("/work/app/../../x")));
        assert!(!is_openable_path(Path::new("..")));
        assert!(is_openable_path(Path::new("/work/app/src/a.rs")));
        assert!(is_openable_path(Path::new("/work/app/..hidden/a..b")));
    }
}

/// The home folder of this computer; a remote server's is not known.
fn home_dir_of(local: bool) -> Option<std::path::PathBuf> {
    local.then(std::env::home_dir).flatten()
}

/// What a thread's header and new-thread screen show of where it runs.
/// `changes` is `None` until Git has listed them.
fn compose_place(
    project: &str,
    directory: &std::path::Path,
    local: bool,
    server_name: Option<&str>,
    home: Option<&std::path::Path>,
    branch: Option<String>,
    changes: Option<&[muxy_protocol::GitFile]>,
) -> Place {
    let machine = match server_name {
        Some(name) if !local => name.to_owned(),
        _ => tr!("This computer").to_string(),
    };
    Place {
        machine,
        local,
        changes: changes.and_then(Changes::of),
        project: project.to_owned(),
        // This machine's home says nothing about a remote server's.
        folder: home_relative(directory, home.filter(|_| local)),
        branch,
        git_project: None,
        draft: None,
    }
}

/// The project whose repository a thread of `project` working in `directory`
/// shows and changes: a worktree the thread started in is a project of its
/// own (the catalog lists it under the pane's project); otherwise the pane's
/// own.
pub(crate) fn git_project_for(
    projects: &[muxy_app_core::Project],
    project: muxy_app_core::ProjectId,
    directory: &std::path::Path,
) -> muxy_app_core::ProjectId {
    let Some(own) = projects.iter().find(|candidate| candidate.id == project) else {
        return project;
    };
    if own.directory == directory {
        return project;
    }
    projects
        .iter()
        .find(|candidate| candidate.server_id == own.server_id && candidate.directory == directory)
        .map_or(project, |candidate| candidate.id)
}

/// `path` with the start of `home` written as `~`.
fn home_relative(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod place_tests {
    use super::home_relative;
    use std::path::Path;

    #[test]
    fn folders_under_home_show_a_tilde_and_others_stay_whole() {
        let home = Some(Path::new("/home/ada"));
        assert_eq!(home_relative(Path::new("/home/ada"), home), "~");
        assert_eq!(
            home_relative(Path::new("/home/ada/code/atur"), home),
            "~/code/atur"
        );
        // A sibling that merely starts with the same letters is not inside.
        assert_eq!(
            home_relative(Path::new("/home/adam/code"), home),
            "/home/adam/code"
        );
        assert_eq!(home_relative(Path::new("/srv/app"), None), "/srv/app");
    }

    #[test]
    fn the_place_shows_changes_only_once_listed_and_names_the_machine() {
        use super::compose_place;
        use muxy_protocol::{GitFile, ServerPath};
        let files = [GitFile {
            path: ServerPath(b"a".to_vec()),
            original_path: None,
            index: b' ',
            worktree: b'M',
            added: Some(4),
            removed: Some(1),
        }];
        let home = Some(Path::new("/home/ada"));
        let dir = Path::new("/home/ada/code/atur");
        let place = |local, name, changes| {
            compose_place("atur", dir, local, name, home, Some("main".into()), changes)
        };

        // Not listed yet: no row; listed and clean: no row either.
        assert_eq!(place(true, None, None).changes, None);
        assert_eq!(place(true, None, Some(&[])).changes, None);
        let listed = place(true, None, Some(&files)).changes.expect("changes");
        assert_eq!((listed.files, listed.added, listed.removed), (1, 4, 1));

        // This computer is named as such and its home is `~`.
        let local = place(true, Some("Laptop"), None);
        assert_eq!(local.machine, crate::tr!("This computer").to_string());
        assert_eq!(local.folder, "~/code/atur");
        assert_eq!(local.branch.as_deref(), Some("main"));

        // A remote server keeps its own name and path: our home is not its.
        let remote = place(false, Some("build-box"), None);
        assert_eq!(remote.machine, "build-box");
        assert_eq!(remote.folder, "/home/ada/code/atur");
        assert_eq!(
            place(false, None, None).machine,
            crate::tr!("This computer").to_string()
        );
    }
}
