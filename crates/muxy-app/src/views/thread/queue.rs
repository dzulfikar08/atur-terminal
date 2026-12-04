//! Prompts waiting for the running turn, above the message box: each can
//! be steered into the turn now, edited or removed. The queue lives on the
//! server, so every app on the thread shows the same one.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use muxy_protocol::{QueueAction, QueueEvent};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::ThreadView;

impl ThreadView {
    /// The thread's queue: the latest change in the records, else what the
    /// server said when the thread opened.
    pub(super) fn queue(&self) -> QueueEvent {
        self.transcript
            .queue()
            .cloned()
            .or_else(|| self.info.as_ref().map(|info| info.queue.clone()))
            .unwrap_or_default()
    }

    /// Asks the server to change a queued prompt.
    pub(super) fn change_queued(&mut self, id: u64, action: QueueAction, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let task = cx.background_spawn(async move { client.change_queued(session, id, action) });
        Self::report(task, cx);
    }

    /// Saves the message box as a queued prompt's text; the text stays
    /// until the server took it, so a failed edit loses nothing.
    pub(super) fn save_queued_edit(&mut self, id: u64, text: String, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let sent = text.clone();
        let task = cx.background_spawn(async move {
            client.change_queued(session, id, QueueAction::Edit(sent))
        });
        cx.spawn(async move |view, cx| {
            let saved = task.await;
            let _ = view.update(cx, |view, cx| {
                view.editing = None;
                match saved {
                    Ok(()) => {
                        if view.input.read(cx).text().trim() == text {
                            view.input.update(cx, |input, cx| input.set_text("", cx));
                            view.close_completion(cx);
                        }
                    }
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Puts a queued prompt's text in the message box; sending saves it.
    fn edit_queued(&mut self, id: u64, text: String, cx: &mut Context<Self>) {
        self.editing = Some(id);
        self.input.update(cx, |input, cx| input.set_text(text, cx));
        cx.notify();
    }

    pub(super) fn cancel_editing(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            self.input.update(cx, |input, cx| input.set_text("", cx));
            self.close_completion(cx);
            cx.notify();
        }
    }

    /// The queued prompts, if any.
    pub(super) fn queue_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let queue = self.queue();
        if queue.prompts.is_empty() {
            return None;
        }
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut panel = div()
            .debug_selector(|| "thread-queue".into())
            .flex()
            .flex_col()
            .gap(metrics.spacing1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .text_size(metrics.font_caption())
                    .text_color(theme.fg_dim)
                    .child(if queue.paused {
                        tr!("Queued, paused: sending again resumes")
                    } else {
                        tr!("Queued, sent when the agent finishes")
                    }),
            );
        for (position, prompt) in queue.prompts.iter().enumerate() {
            panel = panel.child(self.queued_row(position, prompt, cx));
        }
        Some(panel.into_any_element())
    }

    /// One queued prompt: its text, and Edit, Steer and Remove.
    fn queued_row(
        &self,
        position: usize,
        prompt: &muxy_protocol::QueuedPrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let action = |id: String, label: SharedString, tip: bool| {
            div()
                .id(SharedString::from(id.clone()))
                .debug_selector(move || id.clone())
                .flex_none()
                .px(metrics.spacing3())
                .py(metrics.spacing1())
                .rounded(metrics.radius_sm())
                .cursor_pointer()
                .text_size(metrics.font_caption())
                .text_color(if tip { theme.accent } else { theme.fg_muted })
                .hover(|button| button.bg(theme.hover))
                .child(label)
        };
        let id = prompt.id;
        let editing = self.editing == Some(id);
        let text = prompt.text.clone();
        let summary = match (prompt.text.trim().is_empty(), prompt.images.len()) {
            (true, count) => tr!("%@ images", &count.to_string()).to_string(),
            (false, 0) => prompt.text.replace('\n', " "),
            (false, count) => format!(
                "{} · {}",
                prompt.text.replace('\n', " "),
                tr!("%@ images", &count.to_string())
            ),
        };
        div()
            .id(SharedString::from(format!("thread-queued-{id}")))
            .debug_selector(move || format!("thread-queued-{position}"))
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .px(metrics.spacing3())
            .py(metrics.spacing1())
            .rounded(metrics.radius_md())
            .bg(theme.bg)
            .when(editing, |row| row.border_1().border_color(theme.accent))
            .child(IconGlyph::new(Icon::Clock, metrics.icon_sm(), theme.fg_dim))
            .child(
                div()
                    .flex_1()
                    .min_w(gpui::px(0.0))
                    .truncate()
                    .text_size(metrics.font_footnote())
                    .text_color(theme.fg_muted)
                    .child(summary),
            )
            .child(if editing {
                action(
                    format!("thread-queued-cancel-{position}"),
                    tr!("Cancel"),
                    false,
                )
                .on_click(cx.listener(|view, _, _, cx| view.cancel_editing(cx)))
                .into_any_element()
            } else {
                action(format!("thread-queued-edit-{position}"), tr!("Edit"), false)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.edit_queued(id, text.clone(), cx);
                    }))
                    .into_any_element()
            })
            .child(
                action(
                    format!("thread-queued-steer-{position}"),
                    tr!("Steer"),
                    true,
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.change_queued(id, QueueAction::Send, cx);
                })),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "thread-queued-remove-{position}"
                    )))
                    .debug_selector(move || format!("thread-queued-remove-{position}"))
                    .flex_none()
                    .p(metrics.spacing1())
                    .rounded(metrics.radius_sm())
                    .cursor_pointer()
                    .hover(|button| button.bg(theme.hover))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        if view.editing == Some(id) {
                            view.cancel_editing(cx);
                        }
                        view.change_queued(id, QueueAction::Remove, cx);
                    }))
                    .child(IconGlyph::new(Icon::X, metrics.icon_sm(), theme.fg_dim)),
            )
            .into_any_element()
    }
}
