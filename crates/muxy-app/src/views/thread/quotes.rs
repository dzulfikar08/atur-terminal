//! Quotes of the transcript in the message box: parts of the agent's reply,
//! each with an optional comment, sent ahead of the typed message.

use gpui::{
    Anchor, AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    anchored, deferred, div, point, px,
};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::text_input::{InputEvent, InputStyle, TextInput};
use muxy_ui::tr;

use super::ThreadView;
use super::attachments::tooltip;

/// About how wide the quote pill is, to keep it inside the transcript.
const PILL_WIDTH: f32 = 72.0;
/// The lines of a quote that its chip shows.
const CHIP_LINES: usize = 2;

/// A quote waiting in the message box.
pub(super) struct Quote {
    pub(super) id: u64,
    pub(super) text: String,
    /// The one-line note about the quote.
    pub(super) comment: Entity<TextInput>,
    _enter: Subscription,
}

/// A quote and its comment as they go into a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Quoted {
    pub(super) text: String,
    pub(super) comment: String,
}

/// The prompt for `quotes` and the typed message: each quote's lines behind
/// `> `, its comment on the next line, a blank line between quotes and
/// before the message. Empty quotes and comments leave no trace.
pub(super) fn prompt_text(quotes: &[Quoted], typed: &str) -> String {
    let mut parts = Vec::new();
    for quote in quotes {
        let lines: Vec<String> = quote
            .text
            // A table's empty first cell starts with a tab, which stays.
            .trim_matches(['\n', '\r', ' '])
            .lines()
            .map(|line| {
                let line = line.trim_end();
                if line.is_empty() {
                    ">".to_owned()
                } else {
                    format!("> {line}")
                }
            })
            .collect();
        if lines.is_empty() {
            continue;
        }
        let mut part = lines.join("\n");
        let comment = quote.comment.trim();
        if !comment.is_empty() {
            part.push('\n');
            part.push_str(comment);
        }
        parts.push(part);
    }
    let typed = typed.trim();
    if !typed.is_empty() {
        parts.push(typed.to_owned());
    }
    parts.join("\n\n")
}

/// `text` cut to its first `lines` lines, with `…` when there is more.
fn cut(text: &str, lines: usize) -> String {
    let mut shown: Vec<&str> = text.trim().lines().take(lines).collect();
    let more = text.trim().lines().count() > lines;
    if more && let Some(last) = shown.last_mut() {
        *last = last.trim_end();
    }
    let mut out = shown.join("\n");
    if more {
        out.push('…');
    }
    out
}

impl ThreadView {
    /// Adds the selected transcript text as a quote and moves on to the
    /// message box.
    pub(super) fn quote_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.selection.selected() else {
            return;
        };
        self.selection.clear();
        self.quote_text(&text, window, cx);
    }

    /// Adds `text` as a quote, unless it is quoted already, and moves on to
    /// the message box.
    pub(super) fn quote_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.trim_matches(['\n', '\r', ' ']).to_owned();
        if !text.trim().is_empty() && !self.quotes.iter().any(|quote| quote.text == text) {
            self.add_quote(text, window, cx);
        }
        self.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(super) fn add_quote(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let style = InputStyle::compact(&self.theme, &self.metrics);
        let comment = cx.new(|cx| {
            TextInput::new(style, cx)
                .with_placeholder_key(muxy_ui::l10n::tr_key!("Add a comment (optional)"))
        });
        // Enter in the comment goes on to the message.
        let enter = cx.subscribe_in(&comment, window, |view, _, event, window, cx| {
            if matches!(event, InputEvent::Submitted) {
                view.input.focus_handle(cx).focus(window, cx);
            }
        });
        let id = self.next_quote;
        self.next_quote += 1;
        self.quotes.push(Quote {
            id,
            text,
            comment,
            _enter: enter,
        });
    }

    fn remove_quote(&mut self, id: u64, cx: &mut Context<Self>) {
        self.quotes.retain(|quote| quote.id != id);
        cx.notify();
    }

    /// Puts the selected transcript text on the clipboard.
    pub(super) fn copy_selection(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.selection.selected() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    /// The quotes as they go into the next prompt.
    pub(super) fn quoted(&self, cx: &gpui::App) -> Vec<Quoted> {
        self.quotes
            .iter()
            .map(|quote| Quoted {
                text: quote.text.clone(),
                comment: quote.comment.read(cx).text().to_owned(),
            })
            .collect()
    }

    /// Drops the quotes a successful send carried.
    pub(super) fn clear_sent_quotes(&mut self, sent: &[u64]) {
        self.quotes.retain(|quote| !sent.contains(&quote.id));
    }

    /// The chips above the message box, one per quote.
    pub(super) fn quotes_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.quotes.is_empty() {
            return None;
        }
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut column = div().flex().flex_col().gap(metrics.spacing3());
        for (index, quote) in self.quotes.iter().enumerate() {
            let id = quote.id;
            column = column.child(
                div()
                    .debug_selector(move || format!("thread-quote-{index}"))
                    .flex()
                    .items_start()
                    .gap(metrics.spacing3())
                    .pl(metrics.spacing4())
                    .border_l_2()
                    .border_color(theme.accent)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .line_clamp(CHIP_LINES)
                                    .text_size(metrics.font_footnote())
                                    .text_color(theme.fg_muted)
                                    .child(SharedString::from(cut(&quote.text, CHIP_LINES))),
                            )
                            .child(div().flex().child(quote.comment.clone())),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("thread-quote-remove-{index}")))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(18.0))
                            .rounded_full()
                            .cursor_pointer()
                            .hover(|button| button.bg(theme.hover))
                            .tooltip(tooltip(theme, tr!("Remove")))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.remove_quote(id, cx);
                            }))
                            .child(IconGlyph::new(Icon::X, px(10.0), theme.fg_dim)),
                    ),
            );
        }
        Some(column.into_any_element())
    }

    /// The pill that quotes the selection, floating just below the line the
    /// selection ends in, or above it when that line is at the bottom of the
    /// transcript. Nothing while the selection is dragged or its end is not
    /// on screen.
    pub(super) fn quote_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let end = self.selection.end_bounds()?;
        let view = self.list.viewport_bounds();
        if end.top() < view.top() || end.bottom() > view.bottom() {
            return None;
        }
        let gap = metrics.spacing2();
        let height = metrics.control_small() + gap;
        let below = end.bottom() + height <= view.bottom();
        // In a pane too short for the pill either way, none: drawn deferred,
        // it would cover whatever is outside the transcript.
        if !below && end.top() - height < view.top() {
            return None;
        }
        // Right of the selection's end, but inside the transcript.
        let width = metrics.scaled(PILL_WIDTH);
        let x = end.left().min(view.right() - width).max(view.left());
        let (corner, y) = if below {
            (Anchor::TopLeft, end.bottom() + gap)
        } else {
            (Anchor::BottomLeft, end.top() - gap)
        };
        let selection = self.selection.clone();
        let pill = div()
            .id("thread-quote-button")
            .debug_selector(|| "thread-quote-button".into())
            .occlude()
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .px(metrics.spacing4())
            .h(metrics.control_small())
            .rounded_full()
            .bg(theme.raised())
            .border_1()
            .border_color(theme.border)
            .shadow_md()
            .text_size(metrics.font_caption())
            .text_color(theme.fg)
            .cursor_pointer()
            .hover(|button| button.bg(theme.hover))
            // A press here keeps the selection the click then quotes.
            .on_mouse_down(gpui::MouseButton::Left, move |_, _, _| selection.hold())
            .on_click(cx.listener(|view, _, window, cx| view.quote_selection(window, cx)))
            .child(IconGlyph::new(Icon::Quote, metrics.font_caption(), theme.fg))
            .child(tr!("Quote"));
        Some(
            deferred(
                anchored()
                    .position(point(x, y))
                    .anchor(corner)
                    .snap_to_window_with_margin(metrics.spacing3())
                    .child(pill),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(text: &str, comment: &str) -> Quoted {
        Quoted {
            text: text.to_owned(),
            comment: comment.to_owned(),
        }
    }

    #[test]
    fn a_quote_goes_behind_greater_than_signs_with_its_comment_below() {
        let quotes = [quoted("first line\nsecond line", "why is this so?")];
        assert_eq!(
            prompt_text(&quotes, "Please explain."),
            "> first line\n> second line\nwhy is this so?\n\nPlease explain."
        );
    }

    #[test]
    fn quotes_are_told_apart_by_a_blank_line_and_need_no_comment() {
        let quotes = [quoted("one", ""), quoted("two", "  note  ")];
        assert_eq!(prompt_text(&quotes, ""), "> one\n\n> two\nnote");
    }

    #[test]
    fn quotes_alone_make_a_prompt_and_nothing_makes_none() {
        assert_eq!(prompt_text(&[quoted("only", "")], "  "), "> only");
        assert_eq!(prompt_text(&[], "  hello \n"), "hello");
        assert_eq!(prompt_text(&[], "   "), "");
        assert_eq!(prompt_text(&[quoted("  \n ", "lost")], ""), "");
    }

    #[test]
    fn blank_lines_inside_a_quote_keep_the_quote_whole() {
        let quotes = [quoted("a\n\nb\n", "")];
        assert_eq!(prompt_text(&quotes, ""), "> a\n>\n> b");
    }

    #[test]
    fn a_chip_shows_two_lines_and_marks_what_it_cuts() {
        assert_eq!(cut("one\ntwo", 2), "one\ntwo");
        assert_eq!(cut("one\ntwo\nthree", 2), "one\ntwo…");
        assert_eq!(cut("  short  ", 2), "short");
    }
}
