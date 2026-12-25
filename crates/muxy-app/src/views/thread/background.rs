//! What the agent runs in the background (commands, subagents, watches), as
//! one quiet line above the message box: the thread is not finished while
//! any runs, because the agent goes on by itself when one ends.

use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use muxy_protocol::BackgroundEvent;
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::{Phase, ThreadView};

/// "Running in the background: Run the suite", with the number of tasks when
/// there are several.
fn summary(background: &BackgroundEvent) -> SharedString {
    let titles = titles(background).join(" · ");
    match (background.count, titles.is_empty()) {
        (0 | 1, true) => tr!("Running in the background"),
        (0 | 1, false) => tr!("Running in the background: %@", titles.as_str()),
        (count, true) => tr!("%lld running in the background", i64::from(count)),
        (count, false) => tr!(
            "%lld running in the background: %@",
            i64::from(count),
            titles.as_str()
        ),
    }
}

/// The tasks' titles, each on one line.
fn titles(background: &BackgroundEvent) -> Vec<String> {
    background
        .tasks
        .iter()
        .map(|task| task.title.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|title| !title.is_empty())
        .collect()
}

impl ThreadView {
    /// What the agent runs in the background: the latest change in the
    /// records, else what the server said when the thread opened. `None`
    /// when nothing runs, as far as an open thread knows.
    pub(super) fn background(&self) -> Option<&BackgroundEvent> {
        self.transcript
            .background()
            .or_else(|| self.info.as_ref().map(|info| &info.background))
            .filter(|background| background.count > 0 && matches!(self.phase, Phase::Open))
    }

    /// The line above the message box, while something runs.
    pub(super) fn background_row(&self) -> Option<AnyElement> {
        let summary = summary(self.background()?);
        let (theme, metrics) = (&self.theme, &self.metrics);
        Some(
            div()
                .id("thread-background")
                .debug_selector(|| "thread-background".into())
                .flex()
                .items_center()
                .gap(metrics.spacing2())
                .text_size(metrics.font_caption())
                .text_color(theme.fg_dim)
                .child(IconGlyph::new(Icon::Clock, metrics.icon_sm(), theme.fg_dim))
                .child(div().flex_1().min_w(px(0.0)).truncate().child(summary))
                .tooltip(self.tooltip_for(tr!(
                    "The agent goes on by itself when this ends. Stop ends its turn, not this."
                )))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_tasks_and_counts_several() {
        let tasks = |titles: &[&str]| BackgroundEvent {
            count: u32::try_from(titles.len()).unwrap_or(0),
            tasks: titles
                .iter()
                .map(|title| muxy_protocol::BackgroundTask {
                    id: "b".to_owned(),
                    kind: muxy_protocol::ToolKind::Command,
                    title: (*title).to_owned(),
                })
                .collect(),
        };
        assert_eq!(
            summary(&tasks(&["Run the\nsuite"])),
            "Running in the background: Run the suite"
        );
        assert_eq!(
            summary(&tasks(&["Build", "Watch CI"])),
            "2 running in the background: Build · Watch CI"
        );
        assert_eq!(summary(&tasks(&[""])), "Running in the background");
    }
    /// A background subagent's approval outlives the turn; answering it
    /// doesn't start one, and going back leaves nothing running.
    #[test]
    fn the_records_say_what_runs_and_who_waits() {
        use muxy_protocol::{
            AgentState, Approval, ApprovalResolvedEvent, RewoundEvent, ThreadEvent, ThreadRecord,
            ToolKind, TurnFinishedEvent, TurnOutcome, TurnStartedEvent,
        };
        let mut transcript = super::super::transcript::Transcript::default();
        let mut seq = 0;
        let mut add = |transcript: &mut super::super::transcript::Transcript, event| {
            seq += 1;
            transcript.apply(&[ThreadRecord {
                seq,
                time: seq,
                event,
            }]);
        };
        let running = |transcript: &super::super::transcript::Transcript| {
            transcript.background().map(|background| background.count)
        };
        for event in [
            ThreadEvent::TurnStarted(TurnStartedEvent {}),
            ThreadEvent::Background(BackgroundEvent {
                count: 1,
                tasks: Vec::new(),
            }),
            ThreadEvent::ApprovalRequested(Approval {
                id: "p".to_owned(),
                kind: ToolKind::Command,
                title: "ls".to_owned(),
                item: None,
                can_allow_for_session: false,
            }),
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        ] {
            add(&mut transcript, event);
        }
        assert_eq!(running(&transcript), Some(1));
        assert_eq!(transcript.state(), Some(AgentState::Blocked));
        let resolved = ApprovalResolvedEvent {
            id: "p".to_owned(),
            decision: None,
        };
        add(&mut transcript, ThreadEvent::ApprovalResolved(resolved));
        assert_eq!(transcript.state(), Some(AgentState::Done));
        let rewound = RewoundEvent {
            to: 1,
            files: false,
            saved: None,
            not_restored: Vec::new(),
        };
        add(&mut transcript, ThreadEvent::Rewound(rewound));
        assert_eq!(running(&transcript), Some(0));
    }
    #[gpui::test]
    fn the_line_shows_above_the_message_box_while_something_runs(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = muxy_app_core::ThreadPane::new(muxy_protocol::AgentProvider::Claude);
            config.session = muxy_protocol::SessionId::new(3);
            ThreadView::new(
                muxy_app_core::ServerId::local(),
                muxy_protocol::ProjectId::new(),
                std::path::Path::new("/code/atur"),
                config,
                muxy_ui::theme::Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                muxy_ui::theme::Metrics::new(1.0),
                cx,
            )
        });
        let mut shown = |count| {
            view.update(cx, |view, cx| {
                view.opened(super::super::tests::opened(Vec::new(), None, Vec::new()));
                if let Some(info) = view.info.as_mut() {
                    info.background.count = count;
                }
                cx.notify();
            });
            cx.simulate_resize(gpui::size(px(900.0), px(700.0)));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            cx.debug_bounds("thread-background").is_some()
        };
        // In this order: a test window keeps the bounds of what is gone.
        assert!(!shown(0));
        assert!(shown(1));
    }
}
