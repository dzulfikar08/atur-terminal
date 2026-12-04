//! The "Proposed plan" card: the plan an agent in plan mode proposes, with
//! buttons to copy it, save it to the workspace and implement it.

use gpui::{
    AppContext, Context, InteractiveElement, ParentElement, SharedString, Styled, div,
    prelude::FluentBuilder,
};
use muxy_protocol::{AgentState, FilesAction, FilesRequest, ServerPath, ThreadSettings};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::selectable_text::Selector;
use muxy_ui::tr;

use super::ThreadView;
use super::transcript::{self, Block, Entry, Plan};

/// What "Implement" says to the agent once plan mode is off. It is the
/// agent's prompt, not interface text, so it is not translated.
pub(super) const IMPLEMENT_PROMPT: &str = "Implement the plan.";

/// What a thread view knows of its agent's plan mode.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Whether the agent has a plan mode, as the server says.
    pub(super) supported: bool,
    /// "Implement" was pressed and its settings and prompt are not yet
    /// sent, so a second press sends nothing.
    pub(super) implementing: bool,
}

/// The settings "Implement" sends first: the thread's own, without plan mode.
pub(super) fn implementation(current: &ThreadSettings) -> ThreadSettings {
    ThreadSettings {
        plan: false,
        ..current.clone()
    }
}

/// The file "Save to workspace" writes in the project's folder:
/// `plan-<id>.md`, with the agent's ID of the plan cut to a short run of
/// letters and digits so it is a safe file name, or the plan's place in the
/// transcript when the ID has none.
pub(super) fn file_name(item: &str, index: usize) -> String {
    let id: String = item
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if id.is_empty() {
        format!("plan-{index}.md")
    } else {
        format!("plan-{id}.md")
    }
}

impl ThreadView {
    /// The entry of the plan the agent proposed last.
    fn latest_plan(&self) -> Option<usize> {
        self.transcript
            .entries()
            .iter()
            .rposition(|entry| matches!(entry, Entry::Plan(_)))
    }

    /// What "Implement" sends, if the thread can take it now: its session,
    /// the settings without plan mode, and the prompt. Not while the agent
    /// works or waits, or a terminal drives it.
    pub(super) fn implement_requests(
        &self,
    ) -> Option<(muxy_protocol::SessionId, ThreadSettings, &'static str)> {
        let session = self.config.session?;
        let idle = !matches!(self.state(), AgentState::Working | AgentState::Blocked);
        (idle
            && !self.plan_mode.implementing
            && self.busy.is_none()
            && self.terminal().is_none()
            && self.latest_plan().is_some())
        .then(|| (session, implementation(&self.settings()), IMPLEMENT_PROMPT))
    }

    /// Takes what "Implement" sends and holds the button until
    /// [`Self::implemented`], so a second press sends nothing.
    pub(super) fn begin_implementing(
        &mut self,
    ) -> Option<(muxy_protocol::SessionId, ThreadSettings, &'static str)> {
        let request = self.implement_requests()?;
        self.plan_mode.implementing = true;
        Some(request)
    }

    /// The settings and the prompt were sent, or one failed; either way the
    /// button is free again (the thread's own state keeps it hidden while the
    /// agent works).
    pub(super) fn implemented<E: std::fmt::Display>(&mut self, sent: Result<(), E>) {
        self.plan_mode.implementing = false;
        if let Err(error) = sent {
            self.requested = None;
            self.error = Some(error.to_string());
        }
    }

    /// Turns plan mode off and tells the agent to carry the plan out.
    pub(super) fn implement_plan(&mut self, cx: &mut Context<Self>) {
        if self.implement_requests().is_none() {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.error = Some(tr!("Not connected to the server.").to_string());
            cx.notify();
            return;
        };
        let Some((session, settings, prompt)) = self.begin_implementing() else {
            return;
        };
        self.requested = Some(settings.clone());
        self.error = None;
        let task = cx.background_spawn(async move {
            client.configure_thread(session, settings)?;
            client.prompt_thread_with(session, prompt.to_owned(), Vec::new(), false)
        });
        cx.spawn(async move |this, cx| {
            let sent = task.await;
            let _ = this.update(cx, |view, cx| {
                view.implemented(sent);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Writes the plan to [`file_name`] in the project's folder through the
    /// server, so it works for a thread on another computer too. A thread in
    /// a worktree saves to the project's own folder, which is the folder the
    /// server's file requests are about.
    fn save_plan(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(Entry::Plan(plan)) = self.transcript.entries().get(index) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            self.error = Some(tr!("Not connected to the server.").to_string());
            cx.notify();
            return;
        };
        let item = plan.item.clone();
        let name = file_name(&item, index);
        let request = FilesRequest {
            project: self.project,
            action: FilesAction::Write {
                path: ServerPath(name.clone().into_bytes()),
                content: plan.text.clone(),
            },
        };
        self.error = None;
        let task = cx.background_spawn(async move { client.files(request) });
        cx.spawn(async move |this, cx| {
            let written = task.await;
            let _ = this.update(cx, |view, cx| {
                match written {
                    Ok(_) => {
                        view.saved_plans.insert(item, name);
                    }
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The card of a plan: its Markdown, then Copy, Save to workspace and,
    /// on the latest plan, Implement.
    pub(super) fn plan_card(
        &self,
        index: usize,
        plan: &Plan,
        selector: &Selector,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut body = div().flex().flex_col().gap(metrics.spacing5());
        for (at, block) in transcript::blocks(&plan.text).into_iter().enumerate() {
            body = body.child(match block {
                Block::Prose(prose) => self.prose(prose, &format!("{index}.{at}"), selector),
                Block::Code(code) => self.code_block(index, at, code, selector, cx),
            });
        }
        let text = plan.text.clone();
        let saved = self.saved_plans.get(&plan.item).cloned();
        let implement = (self.latest_plan() == Some(index) && self.implement_requests().is_some())
            .then(|| {
                self.button(
                    "plan-implement",
                    tr!("Implement"),
                    true,
                    Self::implement_plan,
                    cx,
                )
            });
        let card = div()
            .id(SharedString::from(format!("thread-plan-{index}")))
            .debug_selector(|| "thread-plan".into())
            .flex()
            .flex_col()
            .gap(metrics.spacing5())
            .p(metrics.spacing6())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.accent)
            .bg(theme.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .text_color(theme.accent)
                    .child(IconGlyph::new(
                        Icon::Checklist,
                        metrics.icon_sm(),
                        theme.accent,
                    ))
                    .child(tr!("Proposed plan")),
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(metrics.spacing4())
                    .child(self.button(
                        &format!("plan-copy-{index}"),
                        tr!("Copy"),
                        false,
                        move |_, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
                        },
                        cx,
                    ))
                    .child(self.button(
                        &format!("plan-save-{index}"),
                        match &saved {
                            Some(name) => tr!("Saved as %@", name.as_str()),
                            None => tr!("Save to workspace"),
                        },
                        false,
                        move |view, cx| view.save_plan(index, cx),
                        cx,
                    ))
                    .when_some(implement, ParentElement::child),
            );
        div().child(card)
    }
}
