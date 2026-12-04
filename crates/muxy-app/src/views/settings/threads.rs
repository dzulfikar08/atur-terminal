use super::{Category, Change, SettingsEvent, SettingsView};
use gpui::{AnyElement, Context};
use muxy_app_core::settings::LineSpacing;
use muxy_ui::controls::{self, Choice};
use muxy_ui::l10n::tr_key;
use muxy_ui::tr;

/// How agent threads read: text size, line spacing, column width.
pub(super) fn rows(view: &SettingsView, cx: &mut Context<SettingsView>) -> Vec<AnyElement> {
    let mut rows = Vec::new();
    for (id, label) in [
        ("thread-font-size", tr_key!("Text size")),
        ("thread-max-width", tr_key!("Maximum reading width")),
    ] {
        if view.matches(Category::Threads, label) {
            rows.push(view.row(id, label, view.field(id)));
        }
    }
    if view.matches(Category::Threads, tr_key!("Line spacing")) {
        let selected = match view.snapshot.settings.thread.line_spacing {
            LineSpacing::Compact => "compact",
            LineSpacing::Normal => "normal",
            LineSpacing::Relaxed => "relaxed",
        };
        rows.push(view.row(
            "thread-line-spacing",
            tr_key!("Line spacing"),
            controls::segmented(
                view.style(),
                "thread-line-spacing",
                &[
                    Choice::new("compact", tr!("Compact")),
                    Choice::new("normal", tr!("Normal")),
                    Choice::new("relaxed", tr!("Relaxed")),
                ],
                selected,
                cx.listener(|_, selected: &gpui::SharedString, _, cx| {
                    cx.emit(SettingsEvent::Change(Change::ThreadSpacing(
                        match selected.as_ref() {
                            "compact" => LineSpacing::Compact,
                            "relaxed" => LineSpacing::Relaxed,
                            _ => LineSpacing::Normal,
                        },
                    )));
                }),
            ),
        ));
    }
    rows
}
