//! Opens the window that imports T3 Code's scheduled tasks.

use gpui::{AppContext as _, Context, Focusable as _};
use muxy_ui::tr;

use super::AppModel;
use crate::views::overlays::Overlay;
use crate::views::t3_tasks::{TasksEvent, TasksView};

impl AppModel {
    pub(crate) fn show_t3_tasks(&mut self, cx: &mut Context<Self>) {
        let server = self.state.current_project().server_id;
        let client = self
            .ready(server)
            .then(|| self.threads.clients.get(&server).cloned())
            .flatten();
        let Some(client) = client else {
            self.thread_connection(server, cx);
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("Connecting to the server… Try again in a moment.").to_string()),
                cx,
            );
            return;
        };
        let projects = self
            .state
            .projects()
            .iter()
            .filter(|project| project.server_id == server)
            .map(|project| project.id)
            .collect();
        let view =
            cx.new(|cx| TasksView::new(self.theme.clone(), self.metrics, client, projects, cx));
        self.focus_later(view.focus_handle(cx), cx);
        self.overlay_subscription = Some(cx.subscribe(&view, |model, _, event, cx| match event {
            TasksEvent::Dismiss => model.dismiss_overlay(cx),
            TasksEvent::Automations => model.show_automations(cx),
        }));
        self.overlay = Some(Overlay::ScheduledTasks(view));
        cx.notify();
    }
}
