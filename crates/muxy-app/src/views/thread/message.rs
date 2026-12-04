//! The buttons that appear when the pointer is over a message: copy its
//! Markdown, or quote it in the message box; on a prompt, edit it from there
//! or revert to before it; on the last reply of a turn, fork from it (see
//! `rewind.rs`).

use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    Context, InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    div, px,
};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::ThreadView;
use super::attachments::tooltip;
use super::find::group;
use super::transcript::Entry;

/// How long a Copy button says Copied.
const COPIED_FOR: Duration = Duration::from_millis(1500);

impl ThreadView {
    /// The text of message `entry` as written, read when a button is used.
    fn message_text(&self, entry: usize) -> Option<String> {
        match self.transcript.entries().get(entry)? {
            Entry::Prompt(text) | Entry::Reply(text) => Some(text.clone()),
            _ => None,
        }
    }

    /// Puts the message on the clipboard as written, and has its Copy
    /// button say so for a moment.
    pub(super) fn copy_message(&mut self, entry: usize, text: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
        self.copied = Some(entry);
        self.copied_reset = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = view.update(cx, |view, cx| {
                if view.copied == Some(entry) {
                    view.copied = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// The Copy and Quote buttons of message `entry`, shown while the
    /// pointer is over the message (`group(entry)`), under it at the side
    /// it sits at. Nothing for a message without text.
    pub(super) fn message_actions(
        &self,
        entry: usize,
        text: &str,
        at_end: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let row = div()
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .h(metrics.scaled(20.0))
            .when(at_end, Styled::justify_end);
        if text.trim().is_empty() {
            return row;
        }
        let copied = self.copied == Some(entry);
        let button = |id: &'static str| {
            div()
                .id(SharedString::from(format!("{id}-{entry}")))
                .occlude()
                .flex()
                .items_center()
                .gap(metrics.spacing2())
                .h(metrics.scaled(18.0))
                .px(metrics.spacing3())
                .rounded(metrics.radius_sm())
                .text_size(self.rel(10.0))
                .text_color(theme.fg_dim)
                .cursor_pointer()
                .hover(|button| button.bg(theme.hover).text_color(theme.fg))
        };
        let offers = self.offers(entry);
        row.opacity(0.0)
            .group_hover(group(entry), |row| row.opacity(1.0))
            .child(
                button("thread-message-copy")
                    .debug_selector(move || format!("thread-message-copy-{entry}"))
                    .tooltip(tooltip(theme, tr!("Copy message")))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        if let Some(text) = view.message_text(entry) {
                            view.copy_message(entry, &text, cx);
                        }
                    }))
                    .when(copied, |button| {
                        button.child(IconGlyph::new(Icon::Check, px(10.0), theme.diff_add))
                    })
                    .child(if copied { tr!("Copied") } else { tr!("Copy") }),
            )
            .child(
                button("thread-message-quote")
                    .debug_selector(move || format!("thread-message-quote-{entry}"))
                    .tooltip(tooltip(theme, tr!("Quote message")))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if let Some(text) = view.message_text(entry) {
                            view.quote_text(&text, window, cx);
                        }
                    }))
                    .child(IconGlyph::new(Icon::Quote, px(10.0), theme.fg_dim))
                    .child(tr!("Quote")),
            )
            .when(offers.edit, |row| {
                row.child(
                    button("thread-message-edit")
                        .debug_selector(move || format!("thread-message-edit-{entry}"))
                        .tooltip(tooltip(
                            theme,
                            tr!("Go back to before this message and send an edited one"),
                        ))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.start_edit(entry, window, cx);
                        }))
                        .child(IconGlyph::new(Icon::Pencil, px(10.0), theme.fg_dim))
                        .child(tr!("Edit from here")),
                )
            })
            .when(offers.revert, |row| {
                row.child(
                    button("thread-message-revert")
                        .debug_selector(move || format!("thread-message-revert-{entry}"))
                        .tooltip(tooltip(
                            theme,
                            tr!("Restore the files to how they were before this message"),
                        ))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.start_revert(entry, cx);
                        }))
                        .child(IconGlyph::new(Icon::Restore, px(10.0), theme.fg_dim))
                        .child(tr!("Revert to here")),
                )
            })
            .when(offers.fork, |row| {
                row.child(
                    button("thread-message-fork")
                        .debug_selector(move || format!("thread-message-fork-{entry}"))
                        .tooltip(tooltip(theme, tr!("Continue from here in a new thread")))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.fork_from(entry, cx);
                        }))
                        .child(IconGlyph::new(Icon::GitBranch, px(10.0), theme.fg_dim))
                        .child(tr!("Fork from here")),
                )
            })
    }
}
