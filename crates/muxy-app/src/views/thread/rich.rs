//! Draws a parsed reply: prose, code blocks and tables, and follows its
//! links.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    AnyElement, Context, FontStyle, FontWeight, HighlightStyle, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, StrikethroughStyle, Styled,
    UnderlineStyle, div, prelude::FluentBuilder, px, relative,
};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::selectable_text::{SelectableText, Selector};
use muxy_ui::theme::Theme;
use muxy_ui::tr;

use super::highlight::{Spans, Token};
use super::inline::{Rich, Style, Target, is_web_link};
use super::markdown::{self, Align, Block, Code, Line, Marker, Table};
use super::{ThreadView, ThreadViewEvent, count, first_lines};

/// The widest and narrowest a table column gets before its cells wrap, in
/// characters.
const COLUMN_MAX: usize = 40;
const COLUMN_MIN: usize = 14;
/// A character's width as a share of the text size, on the generous side.
const CHARACTER: f32 = 0.58;

/// The colour of a token of code.
pub(super) fn token_color(theme: &Theme, token: Token) -> gpui::Hsla {
    match token {
        Token::Comment => theme.syntax.comment,
        Token::Str => theme.syntax.string,
        Token::Number => theme.syntax.number,
        Token::Keyword => theme.syntax.keyword,
        Token::Type => theme.syntax.type_name,
        Token::Added => theme.diff_add,
        Token::Removed => theme.diff_remove,
    }
}

/// The colours of `spans` within the first `len` bytes.
pub(super) fn colors(
    theme: &Theme,
    spans: &Spans,
    len: usize,
) -> Vec<(Range<usize>, HighlightStyle)> {
    spans
        .iter()
        .take_while(|(range, _)| range.start < len)
        .map(|(range, token)| {
            let style = HighlightStyle {
                color: Some(token_color(theme, *token)),
                ..HighlightStyle::default()
            };
            (range.start..range.end.min(len), style)
        })
        .collect()
}

/// The file a link names, in the thread's folder `root` unless it says
/// where it is.
fn resolve(root: &Path, path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => root.join(path),
    }
}

impl ThreadView {
    /// The blocks of the Markdown that entry `entry` shows, read only when
    /// its text changed.
    fn document(&self, entry: usize, text: &str) -> Vec<Rc<Block>> {
        let mut documents = self.documents.borrow_mut();
        let document = documents.entry(entry).or_default();
        let live = entry + 1 == self.transcript.entries().len() && self.running();
        document.update(text, live);
        document.blocks().map(Rc::clone).collect()
    }

    /// A reply's Markdown, one element for each block.
    pub(super) fn markdown(
        &self,
        entry: usize,
        text: &str,
        selector: &Selector,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let document = self.document(entry, text);
        let steps = self.unfolded.get(&entry).copied().unwrap_or(0);
        let shown = markdown::shown(document.iter().map(|block| &**block), steps);
        let mut elements: Vec<AnyElement> = shown
            .blocks
            .into_iter()
            .enumerate()
            .map(|(at, (block, drawn))| match block {
                Block::Prose(lines) => self.prose(
                    &lines[..drawn.min(lines.len())],
                    &format!("{entry}.{at}"),
                    selector,
                ),
                Block::Code(code) => self.code_block(entry, at, (code, drawn), selector, cx),
                Block::Table(table) => self.table(entry, at, (table, drawn), selector),
            })
            .collect();
        if shown.left > 0 {
            elements.push(self.more_reply(entry, shown.left, cx));
        }
        elements
    }

    /// Draws one more step of a cut reply.
    fn show_more(&mut self, entry: usize, cx: &mut Context<Self>) {
        *self.unfolded.entry(entry).or_default() += 1;
        self.list.splice(entry..entry + 1, 1);
        cx.notify();
    }

    /// "… 100 more lines" with the button that draws them: one more step of
    /// lines at a time, so a very long reply never comes back all at once.
    fn more_reply(&self, entry: usize, left: usize, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let label = if left <= markdown::MAX_ENTRY_LINES {
            tr!("Show all")
        } else {
            tr!("Show %lld more", count(markdown::MAX_ENTRY_LINES))
        };
        div()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .text_size(self.rel(12.0))
            .text_color(theme.fg_muted)
            .child(tr!("… %lld more lines", count(left)))
            .child(
                div()
                    .id(SharedString::from(format!("thread-more-{entry}")))
                    .debug_selector(|| "thread-show-more".into())
                    .px(metrics.spacing4())
                    .py(metrics.spacing1())
                    .rounded(metrics.radius_sm())
                    .border_1()
                    .border_color(theme.border)
                    .text_color(theme.fg)
                    .cursor_pointer()
                    .hover(|button| button.bg(theme.hover))
                    .on_click(cx.listener(move |view, _, _, cx| view.show_more(entry, cx)))
                    .child(label),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_lines, reason = "One arm for each kind of line")]
    fn prose(&self, lines: &[Line], key: &str, selector: &Selector) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut column = div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .text_color(theme.fg);
        let step = |depth: usize| {
            metrics.scaled(18.0 * f32::from(u16::try_from(depth.min(8)).unwrap_or(8)))
        };
        let mut at = 0;
        while at < lines.len() {
            // Quoted lines in a row share one bar.
            if matches!(lines[at], Line::Quote(_)) {
                let end = lines[at..]
                    .iter()
                    .position(|line| !matches!(line, Line::Quote(_)))
                    .map_or(lines.len(), |count| at + count);
                let mut quote = div()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .pl(metrics.spacing5())
                    .border_l_2()
                    .border_color(theme.fg_alpha(0.3))
                    .text_color(theme.fg_muted);
                for (line, entry) in lines[at..end].iter().enumerate() {
                    if let Line::Quote(text) = entry {
                        quote = quote.child(self.styled(
                            format!("{key}.{}", at + line),
                            text,
                            selector,
                        ));
                    }
                }
                column = column.child(quote);
                at = end;
                continue;
            }
            let key = format!("{key}.{at}");
            column = column.child(match &lines[at] {
                Line::Heading(level, text) => {
                    // h1 to h3 step down from the largest; h4 and below are
                    // the body's size, in bold.
                    let size = match level {
                        1 => Some(18.0),
                        2 => Some(16.0),
                        3 => Some(14.0),
                        _ => None,
                    };
                    div()
                        .pt(if *level <= 2 {
                            metrics.spacing5()
                        } else {
                            metrics.spacing3()
                        })
                        .font_weight(FontWeight::SEMIBOLD)
                        .when_some(size, |heading, size| heading.text_size(self.rel(size)))
                        .child(self.styled(key, text, selector))
                }
                Line::Item(depth, marker, text) => {
                    let copied: SharedString = match marker {
                        Marker::Bullet => "- ".into(),
                        Marker::Number(number) => format!("{number}. ").into(),
                        Marker::Task(false) => "- [ ] ".into(),
                        Marker::Task(true) => "- [x] ".into(),
                    };
                    let shown = match marker {
                        Marker::Bullet => div()
                            .text_size(self.rel(15.0))
                            .line_height(relative(1.0))
                            .pt(metrics.scaled(1.0))
                            .text_color(theme.fg_muted)
                            .child("•")
                            .into_any_element(),
                        Marker::Number(number) => div()
                            .text_color(theme.fg_muted)
                            .child(SharedString::from(format!("{number}.")))
                            .into_any_element(),
                        Marker::Task(done) => self.checkbox(*done),
                    };
                    div()
                        .flex()
                        .gap(metrics.spacing3())
                        .pl(step(*depth))
                        .child(
                            div()
                                .flex_none()
                                .min_w(metrics.scaled(16.0))
                                .flex()
                                .justify_center()
                                .child(shown),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(self.styled(key, text, selector).copy_prefix(copied)),
                        )
                }
                Line::Continuation(depth, text) => div()
                    .pl(step(*depth) + metrics.scaled(16.0) + metrics.spacing3())
                    .child(self.styled(key, text, selector)),
                Line::Rule => div().my(metrics.spacing3()).h(px(1.0)).bg(theme.border),
                Line::Blank => div().h(metrics.spacing2()),
                // Quotes in a row were drawn above; this one stands alone.
                Line::Text(text) | Line::Quote(text) => {
                    div().child(self.styled(key, text, selector))
                }
            });
            at += 1;
        }
        column.into_any_element()
    }

    /// A task list's box: empty, or filled with a tick.
    fn checkbox(&self, done: bool) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let size = metrics.scaled(15.0);
        div()
            .mt(metrics.scaled(4.0))
            .size(size)
            .flex()
            .items_center()
            .justify_center()
            .rounded(metrics.radius_sm())
            .border_1()
            .border_color(if done { theme.accent } else { theme.fg_muted })
            .when(done, |boxed| {
                boxed.bg(theme.accent).child(IconGlyph::new(
                    Icon::Check,
                    metrics.scaled(11.0),
                    theme.accent_foreground,
                ))
            })
            .into_any_element()
    }

    /// A line with its styles, links and find matches.
    fn styled(&self, key: String, rich: &Rich, selector: &Selector) -> SelectableText {
        let theme = &self.theme;
        let styles = rich.styles.iter().map(|(range, style)| {
            let style = match style {
                Style::Bold => HighlightStyle {
                    font_weight: Some(FontWeight::SEMIBOLD),
                    ..HighlightStyle::default()
                },
                Style::Italic => HighlightStyle {
                    font_style: Some(FontStyle::Italic),
                    ..HighlightStyle::default()
                },
                Style::Strike => HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.0),
                        color: None,
                    }),
                    ..HighlightStyle::default()
                },
                Style::Code => HighlightStyle {
                    background_color: Some(theme.fg_alpha(0.14)),
                    color: Some(theme.accent),
                    ..HighlightStyle::default()
                },
            };
            (range.clone(), style)
        });
        // Another computer's files can't be opened from here.
        let local = self.server.is_local();
        let links: Vec<(Range<usize>, SharedString)> = rich
            .links
            .iter()
            .filter(|(_, target)| local || matches!(target, Target::Web(_)))
            .map(|(range, target)| (range.clone(), target.encode().into()))
            .collect();
        let underlined: Vec<(Range<usize>, HighlightStyle)> = links
            .iter()
            .map(|(range, _)| {
                let style = HighlightStyle {
                    color: Some(theme.syntax.link),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(theme.syntax.link.opacity(0.5)),
                        wavy: false,
                    }),
                    ..HighlightStyle::default()
                };
                (range.clone(), style)
            })
            .collect();
        let highlights: Vec<_> = gpui::combine_highlights(styles, underlined).collect();
        let marks = self.find_marks(&rich.text);
        let highlights = gpui::combine_highlights(highlights, marks).collect();
        // Code is drawn in the monospace family, which a highlight can't set.
        let mut code: Vec<Range<usize>> = rich
            .styles
            .iter()
            .filter(|(_, style)| *style == Style::Code)
            .map(|(range, _)| range.clone())
            .collect();
        code.sort_by_key(|range| range.start);
        let mut families: Vec<(Range<usize>, SharedString)> = Vec::new();
        for range in code {
            match families.last_mut() {
                Some((last, _)) if range.start < last.end => last.end = last.end.max(range.end),
                _ => families.push((range, muxy_ui::font::monospace())),
            }
        }
        selector
            .text(key, rich.text.clone(), highlights)
            .font_families(families)
            .links(links)
    }

    /// A fenced code block of a reply, with its language and a button that
    /// copies it.
    fn code_block(
        &self,
        entry: usize,
        block: usize,
        (code, drawn): (&Code, usize),
        selector: &Selector,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let (shown, left) = if drawn == 0 {
            ("", 0)
        } else {
            first_lines(&code.text, drawn)
        };
        let highlights = gpui::combine_highlights(
            colors(theme, code.spans(), shown.len()),
            self.find_marks(shown),
        )
        .collect();
        let copied = code.text.clone();
        div()
            .p(metrics.spacing5())
            .rounded(metrics.radius_md())
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .text_size(self.rel(10.0))
                    .text_color(theme.fg_dim)
                    .child(SharedString::from(code.lang.clone()))
                    .child(
                        div()
                            .id(SharedString::from(format!("thread-copy-{entry}-{block}")))
                            .px(metrics.spacing3())
                            .rounded(metrics.radius_sm())
                            .cursor_pointer()
                            .hover(|button| button.bg(theme.hover).text_color(theme.fg))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copied.clone(),
                                ));
                            }))
                            .child(tr!("Copy")),
                    ),
            )
            .child(
                div()
                    .font_family(muxy_ui::font::monospace())
                    .text_size(self.rel(11.0))
                    .child(selector.text(format!("{entry}.{block}"), shown.to_owned(), highlights)),
            )
            .when(left > 0, |code| code.child(self.more_line(left)))
            .into_any_element()
    }

    /// A table with aligned columns. Cells wrap as the columns narrow to fit
    /// the pane, down to a floor, past which the table scrolls sideways.
    fn table(
        &self,
        entry: usize,
        block: usize,
        (table, drawn): (&Table, usize),
        selector: &Selector,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let em = metrics.scaled(self.look.font_size);
        let character = em * CHARACTER;
        let pad = metrics.spacing4();
        // A little over the average: a semibold header ("Name") or "380 ms"
        // runs wider than its character count says and would break mid-word.
        let slack = em * 0.6;
        let width = |characters: usize| {
            character * f32::from(u16::try_from(characters.clamp(3, COLUMN_MAX)).unwrap_or(3))
                + slack
                + pad * 2.0
        };
        let columns: Vec<(gpui::Pixels, gpui::Pixels)> = table
            .widths
            .iter()
            .map(|longest| (width(*longest), width((*longest).min(COLUMN_MIN))))
            .collect();
        // The border takes a pixel on each side.
        let natural = columns.iter().fold(px(2.0), |sum, (wide, _)| sum + *wide);
        let floor = columns
            .iter()
            .fold(px(2.0), |sum, (_, narrow)| sum + *narrow);
        let mut rows = div()
            .flex()
            .flex_col()
            .w(natural)
            .max_w_full()
            .min_w(floor)
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(theme.border);
        for (at, cells) in table.rows.iter().take(drawn).enumerate() {
            let mut row = div()
                .flex()
                .w_full()
                .when(at == 0, |row| {
                    row.bg(theme.surface).font_weight(FontWeight::SEMIBOLD)
                })
                .when(at > 0, |row| row.border_t_1().border_color(theme.border));
            for (column, &(wide, narrow)) in columns.iter().enumerate() {
                let frame = div()
                    .flex()
                    .flex_basis(wide)
                    .min_w(narrow)
                    .px(pad)
                    .py(metrics.spacing2());
                // A cell the row does not write is only its space.
                let Some(cell) = cells.get(column) else {
                    row = row.child(frame);
                    continue;
                };
                let align = table.align[column];
                let key = format!("{entry}.{block}.{at}.{column}");
                let text = self.styled(key, cell, selector);
                let text = match (column, at) {
                    // Apart from what precedes the table.
                    (0, 0) => text.copy_join("\n\n"),
                    (0, _) => text.copy_join("\n"),
                    _ => text.copy_join("\t"),
                };
                row = row.child(
                    frame
                        .when(align == Align::Center, Styled::justify_center)
                        .when(align == Align::Right, Styled::justify_end)
                        .child(div().min_w(px(0.0)).child(text)),
                );
            }
            rows = rows.child(row);
        }
        let mut scroller = div()
            .id(SharedString::from(format!("thread-table-{entry}-{block}")))
            .w_full()
            .min_w(px(0.0))
            .overflow_x_scroll()
            .child(rows);
        // The wheel's up and down still scrolls the transcript.
        scroller.style().restrict_scroll_to_axis = Some(true);
        let left = table.rows.len().saturating_sub(drawn);
        div()
            .child(scroller)
            .when(left > 0, |table| {
                table.child(
                    div()
                        .text_size(self.rel(10.0))
                        .text_color(theme.fg_dim)
                        .child(tr!("… %lld more rows", count(left))),
                )
            })
            .into_any_element()
    }

    /// Where the link under the pointer leads, in a corner of the
    /// transcript.
    pub(super) fn link_hint(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let target = self.selection.hovered_link()?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        Some(
            div()
                .absolute()
                .left(metrics.spacing4())
                .bottom(metrics.spacing3())
                .max_w(relative(0.9))
                .px(metrics.spacing4())
                .py(metrics.spacing2())
                .rounded(metrics.radius_sm())
                .border_1()
                .border_color(theme.border)
                .bg(theme.raised())
                .text_size(metrics.font_footnote())
                .text_color(theme.fg_muted)
                .truncate()
                .child(SharedString::from(Target::decode(&target).to_string()))
                .child(self.hint_watch(cx))
                .into_any_element(),
        )
    }

    /// Drops the hint when the block of its link was not drawn: it is
    /// painted after the transcript, which says whether it was.
    fn hint_watch(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selection = self.selection.clone();
        let view = cx.entity().downgrade();
        gpui::canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                if selection.drop_unseen_link() {
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    });
                }
            },
        )
        .absolute()
        .size_0()
    }

    /// Follows a clicked link: web and mail addresses go to the system,
    /// files of this computer to the editor. Nothing else opens.
    pub(super) fn open_link(&mut self, target: &str, cx: &mut Context<Self>) {
        match Target::decode(target) {
            Target::Web(url) if is_web_link(&url) => cx.emit(ThreadViewEvent::OpenLink(url)),
            Target::File(path, line) if self.server.is_local() => {
                // The app checks the file as it opens it, away from the
                // interface.
                cx.emit(ThreadViewEvent::OpenFile {
                    path: resolve(&self.root, &path),
                    line,
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muxy_app_core::{ProjectId, ServerId, ThreadPane};
    use muxy_protocol::{AgentProvider, ItemText, SessionId, ThreadEvent, ThreadRecord};

    /// Draws a reply in a window and tracks its blocks, as a selection does.
    fn drawn<'a>(
        reply: &str,
        first: (&str, &str),
        cx: &'a mut gpui::TestAppContext,
    ) -> (gpui::Entity<ThreadView>, &'a mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Claude);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                muxy_ui::theme::Metrics::new(1.0),
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.0), px(700.0)));
        let record = ThreadRecord {
            seq: 1,
            time: 1,
            event: ThreadEvent::TextDelta(ItemText {
                item: "a".into(),
                text: reply.into(),
            }),
        };
        view.update(cx, |view, cx| {
            view.opened(super::super::tests::opened(vec![record], None, Vec::new()));
            view.selection.begin(
                &SharedString::from(first.0.to_owned()),
                &SharedString::from(first.1.to_owned()),
                0,
                1,
            );
            view.selection.finish();
            cx.notify();
        });
        cx.simulate_resize(gpui::size(px(900.0), px(701.0)));
        (view, cx)
    }

    fn bounds(
        view: &gpui::Entity<ThreadView>,
        key: &str,
        cx: &gpui::VisualTestContext,
    ) -> gpui::Bounds<gpui::Pixels> {
        view.read_with(cx, |view, _| {
            view.selection
                .bounds_of(&SharedString::from(key.to_owned()))
        })
        .expect("block drawn")
    }

    #[gpui::test]
    fn a_click_follows_a_link_and_a_drag_from_it_selects(cx: &mut gpui::TestAppContext) {
        let reply = "https://example.com/a and then some words";
        let (view, cx) = drawn(reply, ("0.0.0", reply), cx);
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = Rc::clone(&opened);
        let _events = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let ThreadViewEvent::OpenLink(url) = event {
                    seen.borrow_mut().push(url.clone());
                }
            })
        });
        let line = bounds(&view, "0.0.0", cx);
        let start = gpui::point(line.left() + px(10.0), line.center().y);
        let away = gpui::point(line.left() + px(200.0), line.center().y);
        let none = gpui::Modifiers::none();

        cx.simulate_mouse_down(start, gpui::MouseButton::Left, none);
        cx.simulate_mouse_move(away, Some(gpui::MouseButton::Left), none);
        cx.simulate_mouse_up(away, gpui::MouseButton::Left, none);
        cx.run_until_parked();
        assert!(opened.borrow().is_empty(), "a drag opens nothing");
        assert!(
            view.read_with(cx, |view, _| view.selection.selected())
                .is_some(),
            "a drag from a link selects"
        );

        cx.simulate_mouse_move(start, None, none);
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.selection.hovered_link())
                .map(|target| target.to_string())
                .as_deref(),
            Some("https://example.com/a")
        );
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, none);
        cx.simulate_mouse_up(start, gpui::MouseButton::Left, none);
        cx.run_until_parked();
        assert_eq!(*opened.borrow(), ["https://example.com/a"]);
    }

    #[gpui::test]
    fn table_columns_line_up_and_a_drag_across_cells_copies_tabs(cx: &mut gpui::TestAppContext) {
        let reply = "| Name | What it does |\n|---|---|\n| one | a much longer cell that has to wrap because it goes on and on past the widest a column gets |\n| two | short |";
        let keys = ["0.0.0.0", "0.0.0.1", "0.0.1.1", "0.0.2.0", "0.0.2.1"];
        let (view, cx) = drawn(reply, ("0.0.0.0", "Name"), cx);
        let [head, what, long, two, short] = keys.map(|key| bounds(&view, key, cx));
        assert_eq!(head.left(), two.left(), "first column");
        assert_eq!(what.left(), long.left(), "second column");
        assert_eq!(what.left(), short.left(), "second column");
        assert!(long.size.height > short.size.height, "the long cell wraps");

        let start = gpui::point(two.left() + px(1.0), two.center().y);
        let end = gpui::point(short.right() - px(1.0), short.center().y);
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, none);
        cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), none);
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, none);
        cx.run_until_parked();
        let selected = view
            .read_with(cx, |view, _| view.selection.selected())
            .expect("selected");
        assert!(selected.starts_with("two\tshor"), "{selected:?}");
    }

    #[gpui::test]
    fn copying_a_table_keeps_empty_cells_in_their_places(cx: &mut gpui::TestAppContext) {
        let reply = "| | b | c |\n|---|---|---|\n| one | two | three |\n| | second | tail |\n| x1 | | zz9 |\n| short. |";
        let (view, cx) = drawn(reply, ("0.0.1.0", "one"), cx);
        let (head, last) = (bounds(&view, "0.0.0.0", cx), bounds(&view, "0.0.4.0", cx));
        // The empty first cell is zero pixels wide, and GPUI 0.3 hit-tests
        // bounds without their far edge, so the drag runs from the end back to it.
        // It starts on the last glyph, the "." after "short", which is left out.
        let start = gpui::point(last.right() - px(1.0), last.center().y);
        let end = gpui::point(head.left() - px(30.0), head.top() - px(30.0));
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, none);
        cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), none);
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, none);
        cx.run_until_parked();
        let selected = view.read_with(cx, |view, _| view.selection.selected());
        assert_eq!(
            selected.as_deref(),
            Some("\tb\tc\none\ttwo\tthree\n\tsecond\ttail\nx1\t\tzz9\nshort")
        );
    }

    #[gpui::test]
    fn the_link_hint_goes_with_its_block(cx: &mut gpui::TestAppContext) {
        let reply = "https://example.com/a";
        let (view, cx) = drawn(reply, ("0.0.0", reply), cx);
        let line = bounds(&view, "0.0.0", cx);
        let at = gpui::point(line.left() + px(10.0), line.center().y);
        cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
        cx.run_until_parked();
        let hovered = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.selection.hovered_link().is_some())
        };
        assert!(hovered(cx));
        // The reply leaves the screen without the pointer moving.
        view.update(cx, |view, cx| {
            view.list.reset(0);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!hovered(cx));
    }

    #[gpui::test]
    fn inline_code_in_its_own_font_still_selects_and_copies_as_written(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = drawn("one `two` three", ("0.0.0", "one two three"), cx);
        let line = bounds(&view, "0.0.0", cx);
        assert!(line.size.width > px(10.0));
        let key = SharedString::from("0.0.0");
        view.update(cx, |view, _| {
            view.selection
                .begin(&key, &SharedString::from("one two three"), 0, 3);
            view.selection.finish();
        });
        let selected = view.read_with(cx, |view, _| view.selection.selected());
        assert_eq!(selected.as_deref(), Some("one two three"));
    }

    #[gpui::test]
    fn a_cut_reply_offers_to_draw_more_a_step_at_a_time(cx: &mut gpui::TestAppContext) {
        let reply = "- item\n".repeat(markdown::MAX_ENTRY_LINES + 10);
        let (view, cx) = drawn(&reply, ("0.0.0", "item"), cx);
        assert!(
            cx.debug_bounds("thread-show-more").is_some(),
            "cut at the budget"
        );
        view.update(cx, |view, cx| view.show_more(0, cx));
        cx.simulate_resize(gpui::size(px(900.0), px(702.0)));
        assert!(
            cx.debug_bounds("thread-show-more").is_none(),
            "all of it drawn"
        );
    }
}
