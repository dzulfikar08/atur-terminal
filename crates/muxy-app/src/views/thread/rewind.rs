//! Going back in a conversation, as the buttons under a message offer:
//! **Edit from here** puts a prompt back in the message box and sends the
//! edit from just before it, **Revert to here** also restores the folder's
//! files to how they were before that prompt (after the server saved how they
//! are now), and **Fork from here** continues a reply in a new thread. What
//! each prompt allows comes from the server's checkpoint records, so an agent
//! that can't do it, a folder that wasn't saved, or a server from before it
//! shows no button.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::transcript::Entry;
use super::{Busy, Phase, ThreadView, ThreadViewEvent};

/// Which way the user is going back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Mode {
    /// The message box holds the prompt; sending it goes back and sends it.
    Edit,
    /// Waiting for the user to confirm going back with no new prompt.
    Revert,
}

/// A going back the user began and has not finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Rewinding {
    /// The record number of the prompt to go back to before.
    pub(super) prompt: u64,
    pub(super) mode: Mode,
    /// The files are restored too.
    pub(super) files: bool,
    /// The files can be restored: the server saved them before that prompt.
    pub(super) saved: bool,
}

/// What the buttons under a message offer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Offers {
    pub(super) edit: bool,
    pub(super) revert: bool,
    pub(super) fork: bool,
}

impl ThreadView {
    /// Whether the thread is in a state to go back or fork: open, with no
    /// turn running or waiting, no terminal holding the conversation, no
    /// request under way and nothing queued.
    fn can_go_back(&self) -> bool {
        matches!(self.phase, Phase::Open)
            && self.config.session.is_some()
            && !self.running()
            && self.terminal().is_none()
            && self.busy.is_none()
            && self.queue().prompts.is_empty()
    }

    /// What message `entry` offers now.
    pub(super) fn offers(&self, entry: usize) -> Offers {
        if !self.can_go_back() {
            return Offers::default();
        }
        match self.transcript.entries().get(entry) {
            Some(Entry::Prompt(_)) => self
                .transcript
                .prompt_record(entry)
                .and_then(|prompt| self.transcript.checkpoint(prompt))
                .map_or_else(Offers::default, |checkpoint| Offers {
                    edit: checkpoint.rewind,
                    revert: checkpoint.rewind && checkpoint.files,
                    fork: false,
                }),
            Some(Entry::Reply(_)) => self
                .transcript
                .turn_ending_with(entry)
                .and_then(|turn| self.transcript.checkpoint(turn))
                .map_or_else(Offers::default, |checkpoint| Offers {
                    fork: checkpoint.fork,
                    ..Offers::default()
                }),
            _ => Offers::default(),
        }
    }

    /// Whether the notice `entry` of a restore offers to put the files back
    /// as they were before it.
    pub(super) fn offers_undo(&self, entry: usize) -> bool {
        self.can_go_back() && self.transcript.undoable(entry).is_some()
    }

    /// Puts the files back as they were before the restore the notice
    /// `entry` tells of; the server saves how they are now first.
    pub(super) fn undo_restore(&mut self, entry: usize, cx: &mut Context<Self>) {
        let (Some(client), Some(session), Some(saved), true) = (
            self.client.clone(),
            self.config.session,
            self.transcript.undoable(entry).map(str::to_owned),
            self.offers_undo(entry),
        ) else {
            return;
        };
        self.busy = Some(Busy::Sending);
        self.error = None;
        let task = cx.background_spawn(async move { client.restore_thread_files(session, saved) });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                if let Err(error) = done {
                    view.error = Some(error.to_string());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Puts the prompt of `entry` in the message box, to send an edit of it
    /// from just before it.
    pub(super) fn start_edit(&mut self, entry: usize, window: &mut Window, cx: &mut Context<Self>) {
        let offers = self.offers(entry);
        let (Some(prompt), true) = (self.transcript.prompt_record(entry), offers.edit) else {
            return;
        };
        let Some(Entry::Prompt(text)) = self.transcript.entries().get(entry).cloned() else {
            return;
        };
        self.editing = None;
        self.rewinding = Some(Rewinding {
            prompt,
            mode: Mode::Edit,
            files: false,
            saved: offers.revert,
        });
        self.error = None;
        self.input.update(cx, |input, cx| input.set_text(text, cx));
        self.input_focus(cx).focus(window, cx);
        cx.notify();
    }

    /// Asks before restoring the files from before the prompt of `entry`.
    pub(super) fn start_revert(&mut self, entry: usize, cx: &mut Context<Self>) {
        let offers = self.offers(entry);
        let (Some(prompt), true) = (self.transcript.prompt_record(entry), offers.revert) else {
            return;
        };
        self.rewinding = Some(Rewinding {
            prompt,
            mode: Mode::Revert,
            files: true,
            saved: true,
        });
        self.error = None;
        cx.notify();
    }

    /// Gives up going back; an edit leaves nothing in the message box.
    pub(super) fn cancel_rewinding(&mut self, cx: &mut Context<Self>) {
        if self
            .rewinding
            .take()
            .is_some_and(|rewinding| rewinding.mode == Mode::Edit)
        {
            self.input.update(cx, |input, cx| input.set_text("", cx));
        }
        cx.notify();
    }

    /// Whether an edit also restores the files.
    pub(super) fn toggle_restore_files(&mut self, cx: &mut Context<Self>) {
        if let Some(rewinding) = &mut self.rewinding
            && rewinding.saved
        {
            rewinding.files = !rewinding.files;
        }
        cx.notify();
    }

    /// Sends the edited prompt from before the prompt it replaces.
    pub(super) fn send_rewound(&mut self, cx: &mut Context<Self>) {
        let Some(rewinding) = self.rewinding.filter(|r| r.mode == Mode::Edit) else {
            return;
        };
        let typed = self.input.read(cx).text().trim().to_owned();
        let text = super::quotes::prompt_text(&self.quoted(cx), &typed);
        if text.is_empty() || self.preparing > 0 || !self.can_go_back() {
            return;
        }
        if !self.attachments.is_empty() {
            self.error = Some(
                tr!("Images can't be sent with an edited message. Remove them first.").to_string(),
            );
            cx.notify();
            return;
        }
        self.sending_quotes = self.quotes.iter().map(|quote| quote.id).collect();
        self.rewind(rewinding.prompt, rewinding.files, Some(text), cx);
    }

    /// Goes back to before the prompt, as confirmed in the card.
    fn confirm_revert(&mut self, files: bool, cx: &mut Context<Self>) {
        let Some(rewinding) = self.rewinding.filter(|r| r.mode == Mode::Revert) else {
            return;
        };
        self.rewind(rewinding.prompt, files && rewinding.saved, None, cx);
    }

    fn rewind(&mut self, prompt: u64, files: bool, text: Option<String>, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        self.busy = Some(Busy::Sending);
        self.error = None;
        let task =
            cx.background_spawn(async move { client.rewind_thread(session, prompt, files, text) });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match done {
                    Ok(()) => {
                        // The rewind's record clears the state too, for other
                        // apps' rewinds; a lost record must not leave it.
                        let rewound = view.rewinding.take();
                        if rewound.is_some_and(|rewinding| rewinding.mode == Mode::Edit) {
                            view.input.update(cx, |input, cx| input.set_text("", cx));
                            let sent = std::mem::take(&mut view.sending_quotes);
                            view.clear_sent_quotes(&sent);
                        }
                    }
                    Err(error) => {
                        view.sending_quotes.clear();
                        view.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Starts a thread that continues from the end of the turn that
    /// message `entry` ends, and has the app show it.
    pub(super) fn fork_from(&mut self, entry: usize, cx: &mut Context<Self>) {
        let (Some(client), Some(session), Some(turn), true) = (
            self.client.clone(),
            self.config.session,
            self.transcript.turn_ending_with(entry),
            self.offers(entry).fork,
        ) else {
            return;
        };
        self.busy = Some(Busy::Sending);
        self.error = None;
        let task = cx.background_spawn(async move { client.fork_thread(session, turn) });
        cx.spawn(async move |this, cx| {
            let forked = task.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match forked {
                    Ok(thread) => cx.emit(ThreadViewEvent::Forked(thread)),
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The strip above the message box while the user goes back: what the
    /// edit does and whether it restores the files, or the question before
    /// a revert.
    pub(super) fn rewind_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rewinding = self.rewinding?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let strip = div()
            .id("thread-rewind")
            .debug_selector(|| "thread-rewind".into())
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .px(metrics.spacing4())
            .py(metrics.spacing3())
            .rounded(metrics.radius_md())
            .bg(theme.bg)
            .border_1()
            .border_color(theme.accent)
            .text_size(metrics.font_footnote())
            .text_color(theme.fg_muted);
        Some(match rewinding.mode {
            Mode::Edit => self.edit_strip(strip, rewinding, cx),
            Mode::Revert => self.revert_strip(strip, cx),
        })
    }

    /// One line of a strip: an icon and what it says.
    fn strip_header(&self, text: SharedString) -> gpui::Div {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex()
            .items_center()
            .gap(metrics.spacing3())
            .child(IconGlyph::new(
                Icon::History,
                metrics.icon_sm(),
                theme.accent,
            ))
            .child(div().flex_1().child(text))
    }

    fn edit_strip(
        &self,
        strip: gpui::Stateful<gpui::Div>,
        rewinding: Rewinding,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        let files = rewinding.files;
        strip
            .child(self.strip_header(tr!(
                "Editing an earlier message. Sending it goes back to that point: the messages after it are hidden."
            )))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .when(rewinding.saved, |row| {
                        row.child(
                            div()
                                .id("thread-rewind-files")
                                .debug_selector(|| "thread-rewind-files".into())
                                .flex()
                                .items_center()
                                .gap(metrics.spacing2())
                                .px(metrics.spacing3())
                                .py(metrics.spacing1())
                                .rounded(metrics.radius_sm())
                                .cursor_pointer()
                                .text_color(if files { theme.fg } else { theme.fg_dim })
                                .hover(|button| button.bg(theme.hover))
                                .on_click(move |_, _, cx| {
                                    let _ = this.update(cx, Self::toggle_restore_files);
                                })
                                .child(IconGlyph::new(
                                    if files {
                                        Icon::CircleCheck
                                    } else {
                                        Icon::Circle
                                    },
                                    metrics.icon_sm(),
                                    if files { theme.accent } else { theme.fg_dim },
                                ))
                                .child(tr!("Also restore my files to before this message")),
                        )
                    })
                    .child(div().flex_1())
                    .child(self.button(
                        "rewind-cancel",
                        tr!("Cancel"),
                        false,
                        Self::cancel_rewinding,
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn revert_strip(&self, strip: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>) -> AnyElement {
        let metrics = &self.metrics;
        strip
            .child(self.strip_header(tr!(
                "Restore files to before this message? Your current files are saved first."
            )))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .child(self.button(
                        "rewind-restore",
                        tr!("Restore"),
                        true,
                        |view, cx| view.confirm_revert(true, cx),
                        cx,
                    ))
                    .child(self.button(
                        "rewind-keep-files",
                        tr!("Go back, keep my files"),
                        false,
                        |view, cx| view.confirm_revert(false, cx),
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(self.button(
                        "rewind-cancel",
                        tr!("Cancel"),
                        false,
                        Self::cancel_rewinding,
                        cx,
                    )),
            )
            .into_any_element()
    }
}
