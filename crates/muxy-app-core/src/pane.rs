use muxy_protocol::{AgentAccess, AgentProvider, SessionId};
use serde::{Deserialize, Serialize};

use crate::PaneId;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: PaneId,
    pub title: String,
    pub content: PaneContent,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaneContent {
    Terminal { session: Option<SessionId> },
    Settings,
    Webview(crate::webview::WebviewDescriptor),
    Browser(crate::browser::BrowserPane),
    Thread(ThreadPane),
}

/// An agent thread's pane: the thread once it started, and the choices it
/// starts with.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThreadPane {
    /// `None` until the first prompt starts the thread.
    pub session: Option<SessionId>,
    pub agent: AgentProvider,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub access: AgentAccess,
    /// The reasoning effort; the model's default when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// Starts in plan mode: the agent proposes a plan and changes nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan: bool,
    /// The folder the thread runs in when it is not its project's own: a
    /// worktree the thread started in. `None` for the project's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<std::path::PathBuf>,
}

impl ThreadPane {
    pub fn new(agent: AgentProvider) -> Self {
        Self {
            session: None,
            agent,
            model: None,
            access: AgentAccess::Ask,
            effort: None,
            fast: false,
            plan: false,
            directory: None,
        }
    }
}

/// A thread pane where it is: its project's server and folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadPlace {
    pub pane: PaneId,
    pub server: crate::ServerId,
    pub project: crate::ProjectId,
    pub directory: std::path::PathBuf,
    pub thread: ThreadPane,
}

impl crate::AppState {
    /// Opens an agent thread tab in `project` and shows it.
    pub fn open_thread(
        &mut self,
        project: crate::ProjectId,
        thread: ThreadPane,
    ) -> Result<(crate::TabId, PaneId), crate::AppError> {
        let tab = crate::Tab::with_content(PaneContent::Thread(thread), "Agent");
        let id = tab.id;
        let pane = tab.panes[0].id;
        let near = self.window().selected_tab.get(&project).copied();
        self.add_tab(project, tab, near)?;
        self.select_project(project)?;
        self.select_tab(project, id)?;
        Ok((id, pane))
    }

    /// The thread a pane shows, if it is a thread pane.
    pub fn thread(&self, pane: PaneId) -> Option<&ThreadPane> {
        self.projects()
            .iter()
            .flat_map(|project| &project.tabs)
            .flat_map(|tab| &tab.panes)
            .find_map(|candidate| match &candidate.content {
                PaneContent::Thread(thread) if candidate.id == pane => Some(thread),
                _ => None,
            })
    }

    /// Every thread pane, with its project's server and folder.
    pub fn thread_places(&self) -> Vec<ThreadPlace> {
        self.projects()
            .iter()
            .flat_map(|project| {
                project
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .filter_map(|pane| match &pane.content {
                        PaneContent::Thread(thread) => Some(ThreadPlace {
                            pane: pane.id,
                            server: project.server_id,
                            project: project.id,
                            directory: thread
                                .directory
                                .clone()
                                .unwrap_or_else(|| project.directory.clone()),
                            thread: thread.clone(),
                        }),
                        _ => None,
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppState;

    #[test]
    fn a_thread_pane_opens_in_its_project_and_survives_saving() {
        let mut state = AppState::bootstrap().expect("state");
        let project = state.home().id;
        let (_, pane) = state
            .open_thread(project, ThreadPane::new(AgentProvider::Claude))
            .expect("thread tab");
        assert_eq!(state.window().active_pane, Some(pane));
        let session = SessionId::new(9).expect("session");
        state
            .set_thread_session(pane, session)
            .expect("session set");
        assert!(state.set_pane_session(pane, Some(session)).is_err());

        let places = state.thread_places();
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].pane, pane);
        assert_eq!(places[0].project, project);
        assert_eq!(places[0].thread.session, Some(session));

        let saved = serde_json::to_string(&state).expect("saved");
        let loaded: AppState = serde_json::from_str(&saved).expect("loaded");
        assert_eq!(loaded.thread(pane), state.thread(pane));
        // Older fields only: model and access take their defaults.
        let content: PaneContent =
            serde_json::from_str(r#"{"type":"thread","session":null,"agent":"Codex"}"#)
                .expect("old thread pane");
        assert_eq!(
            content,
            PaneContent::Thread(ThreadPane::new(AgentProvider::Codex))
        );
    }

    #[test]
    fn a_thread_started_in_a_worktree_keeps_that_folder_across_a_restart() {
        let mut state = AppState::bootstrap().expect("state");
        let project = state.home().id;
        let (_, pane) = state
            .open_thread(project, ThreadPane::new(AgentProvider::Claude))
            .expect("thread tab");
        assert_eq!(
            state.thread_places()[0].directory,
            state.home().directory,
            "a draft runs in its project's folder"
        );
        state
            .set_thread_directory(pane, "/work/atur.feature".into())
            .expect("folder set");
        assert_eq!(
            state.thread_places()[0].directory,
            std::path::Path::new("/work/atur.feature")
        );
        let saved = serde_json::to_string(&state).expect("saved");
        let loaded: AppState = serde_json::from_str(&saved).expect("loaded");
        assert_eq!(
            loaded.thread_places()[0].directory,
            std::path::Path::new("/work/atur.feature")
        );
        // Not a thread pane: refused.
        let terminal = state.open_terminal_tab(project).expect("terminal tab");
        let terminal_pane = state
            .project(project)
            .and_then(|project| project.tabs.iter().find(|tab| tab.id == terminal))
            .map(|tab| tab.panes[0].id)
            .expect("terminal pane");
        assert!(
            state
                .set_thread_directory(terminal_pane, "/x".into())
                .is_err()
        );
    }
}
