//! The threads around a thread: the one that delegated to it and those it
//! delegated to, as chips in the header, and who sent a prompt that no
//! person wrote.

use std::rc::Rc;

use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use muxy_protocol::{Held, HeldReason, PromptFrom, PromptOrigin, ThreadRef};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::draft::MenuRow;
use super::draft_actions::DraftMenu;
use super::{ThreadView, ThreadViewEvent};

/// The line above a prompt another thread sent.
pub(super) fn sender(from: &PromptFrom) -> String {
    let names = from
        .threads
        .iter()
        .map(|thread| name(&thread.title).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    match from.origin {
        PromptOrigin::Report => tr!("Report from %@", names.as_str()),
        PromptOrigin::Task => tr!("Started by the thread %@", names.as_str()),
        PromptOrigin::PullRequest => tr!("News of %@ from GitHub", names.as_str()),
        _ => tr!("Sent by the thread %@", names.as_str()),
    }
    .to_string()
}

fn name(title: &str) -> SharedString {
    if title.trim().is_empty() {
        tr!("New thread")
    } else {
        SharedString::from(title.to_owned())
    }
}

impl ThreadView {
    /// The line that heads a message another thread sent: who sent it, and a
    /// click opens that thread when it is one thread that is not this one.
    pub(super) fn sender_heading(
        &self,
        index: usize,
        from: &PromptFrom,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let target = match (from.origin, from.threads.as_slice()) {
            (PromptOrigin::PullRequest, _) => None,
            (_, [only]) => Some(only.session),
            _ => None,
        };
        let heading = div()
            .id(SharedString::from(format!("thread-sender-{index}")))
            .flex()
            .items_start()
            .gap(metrics.spacing3())
            .pb(metrics.spacing3())
            .text_size(self.rel(11.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .child(
                div()
                    .flex_none()
                    .pt(metrics.scaled(1.0))
                    .child(IconGlyph::new(
                        Icon::Sparkles,
                        metrics.icon_xs(),
                        theme.fg_muted,
                    )),
            )
            .child(div().min_w(px(0.0)).child(SharedString::from(sender(from))));
        match target {
            Some(session) => heading
                .cursor_pointer()
                .hover(|row| row.text_color(theme.fg))
                .tooltip(self.tooltip_for(tr!("Open that thread")))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(ThreadViewEvent::ShowThread(session));
                }))
                .into_any_element(),
            None => heading.into_any_element(),
        }
    }

    /// The thread that delegated to this one.
    fn parent_thread(&self) -> Option<&ThreadRef> {
        self.info.as_ref()?.family.as_ref()?.parent.as_ref()
    }

    /// The threads this one delegated to: those from when it opened, then the
    /// ones its records tell of.
    pub(super) fn child_threads(&self) -> Vec<&ThreadRef> {
        let mut children: Vec<&ThreadRef> = self
            .info
            .as_ref()
            .and_then(|info| info.family.as_ref())
            .map_or_default(|family| family.children.iter().collect());
        for child in self.transcript.children() {
            if !children.iter().any(|known| known.session == child.session) {
                children.push(child);
            }
        }
        children
    }

    /// The header's chips for the parent and the children, if any.
    pub(super) fn family_chips(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut chips = Vec::new();
        if let Some(parent) = self.parent_thread() {
            let session = parent.session;
            let title = name(&parent.title);
            chips.push(
                self.header_button(
                    "thread-parent",
                    Icon::ArrowUpCircle,
                    Some(title.clone()),
                    tr!("Delegated by %@", title.as_ref()),
                    false,
                    true,
                    move |_, _, cx| cx.emit(ThreadViewEvent::ShowThread(session)),
                    cx,
                )
                .into_any_element(),
            );
        }
        let children = self.child_threads().len();
        if children > 0 {
            let label = if children == 1 {
                tr!("1 delegated thread")
            } else {
                tr!(
                    "%lld delegated threads",
                    i64::try_from(children).unwrap_or(i64::MAX)
                )
            };
            let button = self
                .header_button(
                    "thread-children",
                    Icon::Sparkles,
                    Some(label),
                    tr!("Threads this one delegated to"),
                    self.draft.menu == Some(DraftMenu::Children),
                    true,
                    |view, _, cx| view.toggle_draft_menu(DraftMenu::Children, cx),
                    cx,
                )
                .into_any_element();
            chips.push(self.menu_around(DraftMenu::Children, button, Self::children_menu, cx));
        }
        chips
    }

    /// What waits for the user.
    fn held(&self) -> Option<Held> {
        self.transcript.held().map_or_else(
            || self.info.as_ref().and_then(|info| info.held),
            |event| event.held,
        )
    }

    /// The line above the message box while something from other threads
    /// waits for the user, with the button that lets it in.
    pub(super) fn held_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let held = self.held()?;
        let why = match held.reason {
            HeldReason::Stopped => tr!("You stopped this thread"),
            HeldReason::Turns => tr!("Other threads kept this one going for a while"),
            HeldReason::ServerDied => tr!("The server was started again"),
            HeldReason::Unrecognized(_) => tr!("Held"),
        };
        let waits = if held.waiting == 1 {
            tr!("1 message from another thread waits")
        } else {
            tr!(
                "%lld messages from other threads wait",
                i64::from(held.waiting)
            )
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        Some(
            div()
                .id("thread-held")
                .debug_selector(|| "thread-held".into())
                .flex()
                .items_center()
                .gap(metrics.spacing2())
                .text_size(metrics.font_caption())
                .text_color(theme.fg_muted)
                .child(IconGlyph::new(
                    Icon::Clock,
                    metrics.icon_sm(),
                    theme.fg_muted,
                ))
                .child(
                    // Wraps: how many messages wait is the part to read, and
                    // a truncated line cut it off on a narrow pane.
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(SharedString::from(format!("{why}. {waits}"))),
                )
                .child(
                    div()
                        .id("thread-go-on")
                        .debug_selector(|| "thread-go-on".into())
                        .flex_none()
                        .px(metrics.spacing3())
                        .py(metrics.spacing1())
                        .rounded(metrics.radius_sm())
                        .border_1()
                        .border_color(theme.border)
                        .cursor_pointer()
                        .text_color(theme.fg)
                        .hover(|button| button.bg(theme.hover))
                        .on_click(cx.listener(|view, _, _, cx| view.go_on(cx)))
                        .child(tr!("Continue")),
                )
                .into_any_element(),
        )
    }

    fn go_on(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let task = cx.background_spawn(async move { client.go_on_thread(session) });
        Self::report(task, cx);
    }

    fn children_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self
            .child_threads()
            .into_iter()
            .map(|child| {
                let session = child.session;
                MenuRow {
                    label: name(&child.title),
                    detail: None,
                    icon: None,
                    checked: false,
                    enabled: true,
                    action: Rc::new(move |view, _, cx| {
                        view.close_draft_menu(cx);
                        cx.emit(ThreadViewEvent::ShowThread(session));
                    }),
                }
            })
            .collect();
        self.draft_menu_panel("thread-children", rows, None, cx)
    }
}
