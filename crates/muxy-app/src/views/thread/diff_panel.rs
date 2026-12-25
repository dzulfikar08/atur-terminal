//! The diff side panel of a thread's pane: the files the agent changed, by
//! turn, stacked or side by side, as T3 Code shows them beside its thread.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, AppContext, Context, FontWeight, HighlightStyle, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, canvas, div,
    prelude::FluentBuilder, px, relative,
};
use muxy_ui::components::{ButtonInteraction, IconGlyph};
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::diff::{self, Combined, FileDiff, Hunk, SplitRow, TurnChanges};
use super::highlight::{Lang, Spans};
use super::rich::colors;
use super::transcript::DiffLine;
use super::{MAX_LINES, ThreadView, ThreadViewEvent, count, diff_color};

/// Panes narrower than this (at normal size) give the panel their whole
/// width instead of sharing it with the conversation.
const NARROW: f32 = 760.0;
/// The panel's share of a wide pane, within these widths.
const SHARE: f32 = 0.45;
const MIN_WIDTH: f32 = 360.0;
const MAX_WIDTH: f32 = 680.0;
/// The tallest the file list gets before it scrolls.
const LIST_HEIGHT: f32 = 140.0;
/// The width of a line number's column.
const GUTTER: f32 = 36.0;

/// Which turns the panel shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Scope {
    /// The latest turn that changed files.
    #[default]
    Latest,
    /// One turn, by the number of its first diff record.
    Turn(u64),
    /// Every turn's changes, a file's turns one after the other.
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Layout {
    /// One column, removed lines above the added ones.
    #[default]
    Stacked,
    /// The old file left, the new one right.
    Split,
}

/// The panel's state, kept per thread view.
#[derive(Default)]
pub(super) struct DiffPanel {
    pub(super) open: bool,
    pub(super) hide_tests: bool,
    /// The list of turns is open under the header.
    pub(super) picking: bool,
    pub(super) scope: Scope,
    pub(super) layout: Layout,
    /// The path of the file shown; the first when it is gone or none.
    pub(super) file: Option<String>,
    /// The pane's width as last drawn, 0 before the first draw.
    width: Rc<Cell<f32>>,
    /// The pane's height as last drawn, 0 before the first draw.
    height: Rc<Cell<f32>>,
}

/// What the file list and header count.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub(super) files: usize,
    pub(super) added: usize,
    pub(super) removed: usize,
}

impl ThreadView {
    pub(super) fn toggle_diff_panel(&mut self, cx: &mut Context<Self>) {
        // A draft has no turns: arming the panel would pop it open after
        // the first prompt.
        if self.is_draft() {
            return;
        }
        self.diff_panel.open = !self.diff_panel.open;
        self.diff_panel.picking = false;
        cx.notify();
    }

    /// Opens the panel at `entry`'s turn, on `file` or the first one.
    pub(super) fn open_diff_panel_at(
        &mut self,
        entry: usize,
        file: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(seq) = self.transcript.turn_of(entry).map(|turn| turn.seq) else {
            return;
        };
        self.diff_panel.open = true;
        self.diff_panel.picking = false;
        self.diff_panel.scope = Scope::Turn(seq);
        self.diff_panel.file = file;
        cx.notify();
    }

    fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.diff_panel.scope = scope;
        self.diff_panel.picking = false;
        self.diff_panel.file = None;
        cx.notify();
    }

    fn toggle_hide_tests(&mut self, cx: &mut Context<Self>) {
        self.diff_panel.hide_tests = !self.diff_panel.hide_tests;
        cx.notify();
    }

    fn toggle_layout(&mut self, cx: &mut Context<Self>) {
        self.diff_panel.layout = match self.diff_panel.layout {
            Layout::Stacked => Layout::Split,
            Layout::Split => Layout::Stacked,
        };
        cx.notify();
    }

    fn select_diff_file(&mut self, path: &str, cx: &mut Context<Self>) {
        self.diff_panel.file = Some(path.to_owned());
        cx.notify();
    }

    /// Asks the app to open `path` (of the thread's folder) in the editor, at
    /// `line` when the opener goes there.
    fn open_in_editor(&self, path: &str, line: Option<u32>, cx: &mut Context<Self>) {
        // An empty path stays empty, for the app to refuse; the folder
        // itself is not a file.
        let path = if path.trim().is_empty() {
            std::path::PathBuf::new()
        } else {
            self.root.join(path)
        };
        cx.emit(ThreadViewEvent::OpenFile { path, line });
    }

    /// The turns the scope names, oldest first; the latest when the scope's
    /// turn is gone.
    pub(super) fn scoped_turns(&self) -> Vec<&TurnChanges> {
        let turns = self.transcript.turns();
        match self.diff_panel.scope {
            Scope::All => turns.iter().collect(),
            Scope::Turn(seq) => {
                let found: Vec<&TurnChanges> =
                    turns.iter().filter(|turn| turn.seq == seq).collect();
                if found.is_empty() {
                    turns.last().into_iter().collect()
                } else {
                    found
                }
            }
            Scope::Latest => turns.last().into_iter().collect(),
        }
    }

    /// The files of the scoped turns, without test files when they are hidden.
    pub(super) fn diff_files(&self) -> Vec<Combined<'_>> {
        let mut files = diff::combine(&self.scoped_turns());
        if self.diff_panel.hide_tests {
            files.retain(|file| !diff::is_test_path(file.path));
        }
        files
    }

    /// The panel's width in the pane: its own, or the whole pane's when the
    /// pane is narrow.
    pub(super) fn diff_panel_is_full(&self) -> bool {
        let width = self.diff_panel.width.get();
        width > 0.0 && width < self.metrics.scaled(NARROW).into()
    }

    /// The pane's width as last drawn, 0 before the first draw.
    pub(super) fn diff_panel_width(&self) -> f32 {
        self.diff_panel.width.get()
    }

    /// The pane's height as last drawn, 0 before the first draw.
    pub(super) fn diff_panel_height(&self) -> f32 {
        self.diff_panel.height.get()
    }

    /// Measures the pane as it draws, for the next draw's choice of size.
    pub(super) fn pane_meter(&self) -> AnyElement {
        let width = Rc::clone(&self.diff_panel.width);
        let height = Rc::clone(&self.diff_panel.height);
        canvas(
            move |bounds, window, _| {
                let (new_width, new_height) =
                    (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let moved = (width.get() - new_width).abs() >= 1.0
                    || (height.get() - new_height).abs() >= 1.0;
                width.set(new_width);
                height.set(new_height);
                // What was drawn followed the size of the draw before; draw
                // once more when the pane changed size.
                if moved {
                    window.request_animation_frame();
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    fn turn_label(turn: &TurnChanges) -> SharedString {
        let number = tr!("Turn %lld", count(turn.number));
        if turn.hint.is_empty() {
            number
        } else {
            SharedString::from(format!("{number} · {}", turn.hint))
        }
    }

    fn scope_label(&self) -> SharedString {
        match self.diff_panel.scope {
            Scope::Latest => tr!("Latest turn"),
            Scope::All => tr!("All turns"),
            Scope::Turn(_) => self
                .scoped_turns()
                .first()
                .map_or_else(|| tr!("Latest turn"), |turn| Self::turn_label(turn)),
        }
    }

    /// The panel beside the conversation.
    pub(super) fn diff_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let files = self.diff_files();
        let shown = files
            .iter()
            .find(|file| self.diff_panel.file.as_deref() == Some(file.path))
            .or_else(|| files.first());
        let full = self.diff_panel_is_full();
        div()
            .id("thread-diff-panel")
            .debug_selector(|| "thread-diff-panel".into())
            .flex_none()
            .flex()
            .flex_col()
            .min_h(px(0.0))
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .when(full, |panel| panel.flex_1().min_w(px(0.0)))
            .when(!full, |panel| {
                panel
                    .w(relative(SHARE))
                    .min_w(metrics.scaled(MIN_WIDTH))
                    .max_w(metrics.scaled(MAX_WIDTH))
            })
            .child(self.diff_header(cx))
            .when(self.diff_panel.picking, |panel| {
                panel.child(self.scope_menu(cx))
            })
            .child(self.diff_summary(&files))
            .child(self.file_list(&files, shown.map(|file| file.path), cx))
            .child(match shown {
                Some(file) => self.file_diff(file, cx),
                None => self.diff_empty(),
            })
            .into_any_element()
    }

    fn diff_empty(&self) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let text = if self.transcript.turns().is_empty() {
            tr!("No changes yet")
        } else {
            tr!("No files to show")
        };
        div()
            .id("thread-diff-empty")
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .text_size(metrics.font_footnote())
            .text_color(theme.fg_dim)
            .child(text)
            .into_any_element()
    }

    pub(super) fn icon_button(
        &self,
        id: &'static str,
        icon: Icon,
        active: bool,
        tip: SharedString,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        let tooltip_theme = theme.clone();
        div()
            .id(id)
            .debug_selector(|| id.into())
            .flex_none()
            .size(metrics.control_medium())
            .flex()
            .items_center()
            .justify_center()
            .rounded(metrics.radius_sm())
            .cursor_pointer()
            .when(active, |button| button.bg(theme.accent_soft))
            .hover(|hover| hover.bg(theme.hover))
            .tooltip(move |_, cx| {
                let tip = tip.clone();
                cx.new(|_| {
                    muxy_ui::components::Tooltip::new(
                        tip,
                        tooltip_theme.raised(),
                        tooltip_theme.fg,
                        tooltip_theme.border,
                        tooltip_theme.bg,
                    )
                })
                .into()
            })
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| on_click(view, cx));
            })
            .child(IconGlyph::new(
                icon,
                metrics.icon_md(),
                if active { theme.fg } else { theme.fg_muted },
            ))
    }

    /// A text button of the panel's header, lit while its setting is on.
    fn text_toggle(
        &self,
        id: &'static str,
        label: SharedString,
        active: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        div()
            .id(id)
            .debug_selector(|| id.into())
            .flex_none()
            .h(metrics.control_medium())
            .px(metrics.spacing4())
            .flex()
            .items_center()
            .rounded(metrics.radius_sm())
            .text_size(metrics.font_footnote())
            .cursor_pointer()
            .border_1()
            .border_color(if active { theme.accent } else { theme.border })
            .text_color(if active { theme.fg } else { theme.fg_muted })
            .when(active, |button| button.bg(theme.accent_soft))
            .hover(|hover| hover.bg(theme.hover))
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| on_click(view, cx));
            })
            .child(label)
    }

    fn diff_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let picking = self.diff_panel.picking;
        let this = cx.entity().downgrade();
        let picker = div()
            .id("thread-diff-picker")
            .debug_selector(|| "thread-diff-picker".into())
            .flex_1()
            .min_w(px(0.0))
            .h(metrics.control_medium())
            .px(metrics.spacing4())
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .rounded(metrics.radius_sm())
            .cursor_pointer()
            .text_size(metrics.font_footnote())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg)
            .hover(|hover| hover.bg(theme.hover))
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| {
                    view.diff_panel.picking = !view.diff_panel.picking;
                    cx.notify();
                });
            })
            .child(div().min_w(px(0.0)).truncate().child(self.scope_label()))
            .child(IconGlyph::new(
                if picking {
                    Icon::ChevronUp
                } else {
                    Icon::ChevronDown
                },
                metrics.icon_xs(),
                theme.fg_dim,
            ));
        let split = self.diff_panel.layout == Layout::Split;
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .h(metrics.header_height())
            .px(metrics.spacing4())
            .border_b_1()
            .border_color(theme.border)
            .child(picker)
            .child(self.text_toggle(
                "thread-diff-hide-tests",
                tr!("Hide test files"),
                self.diff_panel.hide_tests,
                Self::toggle_hide_tests,
                cx,
            ))
            .child(self.icon_button(
                "thread-diff-layout",
                if split { Icon::Columns } else { Icon::Rows },
                split,
                if split {
                    tr!("Show stacked")
                } else {
                    tr!("Show side by side")
                },
                Self::toggle_layout,
                cx,
            ))
            .child(self.icon_button(
                "thread-diff-close",
                Icon::X,
                false,
                tr!("Close the diff panel"),
                Self::toggle_diff_panel,
                cx,
            ))
            .into_any_element()
    }

    /// The choices of the turn picker: the latest turn, the earlier ones
    /// from the newest, and all of them.
    fn scope_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let turns = self.transcript.turns();
        let mut options = vec![(tr!("Latest turn"), Scope::Latest)];
        if let Some((_, earlier)) = turns.split_last() {
            for turn in earlier.iter().rev() {
                options.push((Self::turn_label(turn), Scope::Turn(turn.seq)));
            }
        }
        options.push((tr!("All turns"), Scope::All));
        let mut menu = div()
            .id("thread-diff-scopes")
            .flex_none()
            .max_h(metrics.scaled(220.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p(metrics.spacing2())
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface);
        for (label, scope) in options {
            let selected = self.diff_panel.scope == scope;
            let id = match scope {
                Scope::Latest => "thread-diff-scope-latest".to_owned(),
                Scope::All => "thread-diff-scope-all".to_owned(),
                Scope::Turn(seq) => format!("thread-diff-scope-{seq}"),
            };
            let selector = id.clone();
            let this = cx.entity().downgrade();
            menu = menu.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .flex_none()
                    .px(metrics.spacing4())
                    .py(metrics.spacing2())
                    .rounded(metrics.radius_sm())
                    .cursor_pointer()
                    .truncate()
                    .text_size(metrics.font_footnote())
                    .text_color(if selected { theme.fg } else { theme.fg_muted })
                    .when(selected, |row| row.bg(theme.accent_soft))
                    .hover(|hover| hover.bg(theme.hover))
                    .button_interaction(move |_, _, cx| {
                        let _ = this.update(cx, |view, cx| view.set_scope(scope, cx));
                    })
                    .child(label),
            );
        }
        menu.into_any_element()
    }

    fn diff_summary(&self, files: &[Combined<'_>]) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let total = totals(files);
        div()
            .id("thread-diff-summary")
            .debug_selector(|| "thread-diff-summary".into())
            .flex_none()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .px(metrics.spacing6())
            .py(metrics.spacing3())
            .text_size(metrics.font_caption())
            .text_color(theme.fg_dim)
            .child(tr!("%lld files", count(total.files)))
            .child(counts(theme, *metrics, total.added, total.removed))
            .into_any_element()
    }

    /// The files as a list, each with the folder dimmed after its name.
    fn file_list(
        &self,
        files: &[Combined<'_>],
        shown: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut list = div()
            .id("thread-diff-files")
            .flex_none()
            .max_h(metrics.scaled(LIST_HEIGHT))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .px(metrics.spacing2())
            .pb(metrics.spacing2())
            .border_b_1()
            .border_color(theme.border);
        for (index, file) in files.iter().enumerate() {
            let (folder, name) = file.path.rsplit_once('/').unwrap_or(("", file.path));
            let selected = shown == Some(file.path);
            let path = file.path.to_owned();
            let this = cx.entity().downgrade();
            let id = format!("thread-diff-file-{index}");
            let selector = id.clone();
            list = list.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .px(metrics.spacing4())
                    .py(metrics.spacing1())
                    .rounded(metrics.radius_sm())
                    .cursor_pointer()
                    .text_size(metrics.font_footnote())
                    .when(selected, |row| row.bg(theme.accent_soft))
                    .hover(|hover| hover.bg(theme.hover))
                    .button_interaction(move |_, _, cx| {
                        let _ = this.update(cx, |view, cx| view.select_diff_file(&path, cx));
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .gap(metrics.spacing3())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.fg)
                                    .child(SharedString::from(name.to_owned())),
                            )
                            .when(!folder.is_empty(), |row| {
                                row.child(
                                    div()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_color(theme.fg_dim)
                                        .child(SharedString::from(folder.to_owned())),
                                )
                            }),
                    )
                    .child(counts(theme, *metrics, file.added, file.removed)),
            );
        }
        list.into_any_element()
    }

    /// The file's header with its open-in-editor button, then what each
    /// turn did to it.
    fn file_diff(&self, file: &Combined<'_>, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let path = file.path.to_owned();
        let line = file.parts.iter().find_map(|(_, part)| part.first_change());
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .px(metrics.spacing6())
            .h(metrics.header_height())
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .font_family(muxy_ui::font::monospace())
                    .text_size(metrics.font_footnote())
                    .text_color(theme.fg)
                    .child(SharedString::from(file.path.to_owned())),
            )
            .child(counts(theme, *metrics, file.added, file.removed))
            .child(self.text_toggle(
                "thread-diff-open-editor",
                tr!("Open in editor"),
                false,
                move |view, cx| view.open_in_editor(&path, line, cx),
                cx,
            ));
        let mut budget = MAX_LINES;
        let mut body = div()
            .id("thread-diff-body")
            .debug_selector(|| match self.diff_panel.layout {
                Layout::Stacked => "thread-diff-stacked".into(),
                Layout::Split => "thread-diff-split".into(),
            })
            .flex_1()
            .min_h(px(0.0))
            .overflow_scroll()
            .flex()
            .flex_col()
            .py(metrics.spacing3())
            .font_family(muxy_ui::font::monospace())
            .text_size(metrics.font_footnote());
        let labelled = file.parts.len() > 1 || self.diff_panel.scope == Scope::All;
        for (number, part) in &file.parts {
            if labelled {
                // A divider is a row of the budget like any other.
                if budget == 0 {
                    break;
                }
                budget -= 1;
                body = body.child(self.turn_divider(*number));
            }
            body = body.child(self.file_part(part, &mut budget));
        }
        if budget == 0 {
            let split = self.diff_panel.layout == Layout::Split;
            let total = file
                .parts
                .iter()
                .map(|(_, part)| part.rows(split) + usize::from(labelled))
                .sum::<usize>();
            let left = total.saturating_sub(MAX_LINES);
            if left > 0 {
                body = body.child(div().px(metrics.spacing6()).child(self.more_line(left)));
            }
        }
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn turn_divider(&self, number: usize) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex_none()
            .px(metrics.spacing6())
            .py(metrics.spacing2())
            .mt(metrics.spacing3())
            .text_size(metrics.font_caption())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_dim)
            .child(tr!("Turn %lld", count(number)))
            .into_any_element()
    }

    /// The rows of one turn's diff of a file, as many as `budget` has left.
    fn file_part(&self, part: &FileDiff, budget: &mut usize) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut rows = div().flex().flex_col();
        if part.binary && *budget > 0 {
            *budget -= 1;
            rows = rows.child(
                div()
                    .px(metrics.spacing6())
                    .text_color(theme.fg_dim)
                    .child(tr!("Binary file changed")),
            );
        }
        let lang = Lang::of_path(&part.path).filter(|lang| *lang != Lang::Diff);
        for hunk in &part.hunks {
            let spans = |line| lang.and_then(|lang| hunk.colors(lang, line));
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            rows = rows.child(self.hunk_header(hunk));
            match self.diff_panel.layout {
                Layout::Stacked => {
                    for line in hunk.lines.iter().take(*budget) {
                        rows = rows.child(self.stacked_row(line, spans(line)));
                    }
                    *budget = budget.saturating_sub(hunk.lines.len());
                }
                Layout::Split => {
                    let split = diff::split_rows(&hunk.lines);
                    for row in split.iter().take(*budget) {
                        let colors = [row.left.and_then(spans), row.right.and_then(spans)];
                        rows = rows.child(self.split_row(row, colors));
                    }
                    *budget = budget.saturating_sub(split.len());
                }
            }
        }
        rows.into_any_element()
    }

    fn hunk_header(&self, hunk: &Hunk) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex_none()
            .h(metrics.line_height_compact())
            .px(metrics.spacing6())
            .mt(metrics.spacing2())
            .whitespace_nowrap()
            .bg(theme.surface)
            .text_color(diff_color(theme, DiffLine::Hunk))
            .child(SharedString::from(hunk.header.clone()))
            .into_any_element()
    }

    /// A line number in its column; blank for none.
    fn gutter(&self, number: Option<u32>) -> AnyElement {
        let metrics = &self.metrics;
        div()
            .flex_none()
            .w(metrics.scaled(GUTTER))
            .pr(metrics.spacing3())
            .flex()
            .justify_end()
            .text_color(self.theme.fg_dim)
            .child(SharedString::from(
                number.map_or_default(|number| number.to_string()),
            ))
            .into_any_element()
    }

    /// The tint a changed line sits on.
    fn tint(&self, kind: DiffLine) -> Option<gpui::Hsla> {
        match kind {
            DiffLine::Added => Some(self.theme.diff_add.opacity(0.14)),
            DiffLine::Removed => Some(self.theme.diff_remove.opacity(0.14)),
            _ => None,
        }
    }

    fn stacked_row(&self, line: &diff::Line, spans: Option<&Spans>) -> AnyElement {
        let metrics = &self.metrics;
        let sign = match line.kind {
            DiffLine::Added => "+",
            DiffLine::Removed => "-",
            _ => " ",
        };
        div()
            .flex_none()
            .min_w_full()
            .h(metrics.line_height_compact())
            .flex()
            .whitespace_nowrap()
            .when_some(self.tint(line.kind), Styled::bg)
            .child(self.gutter(line.old))
            .child(self.gutter(line.new))
            .child(self.code_text(line.kind, &format!("{sign} "), &line.text, spans))
            .into_any_element()
    }

    /// A diff line's text after its `sign`: in the colours of its language
    /// when that is known, the tint and the sign then telling the change.
    fn code_text(
        &self,
        kind: DiffLine,
        sign: &str,
        text: &str,
        spans: Option<&Spans>,
    ) -> gpui::Div {
        let theme = &self.theme;
        let changed = match kind {
            DiffLine::Context => theme.fg_muted,
            kind => diff_color(theme, kind),
        };
        let shown = SharedString::from(format!("{sign}{text}"));
        let Some(spans) = spans else {
            return div().text_color(changed).child(shown);
        };
        let marked = HighlightStyle {
            color: Some(changed),
            ..HighlightStyle::default()
        };
        let mut highlights = vec![(0..sign.len(), marked)];
        highlights.extend(
            colors(theme, spans, text.len())
                .into_iter()
                .map(|(range, style)| (range.start + sign.len()..range.end + sign.len(), style)),
        );
        highlights.retain(|(range, _)| !range.is_empty());
        let base = match kind {
            DiffLine::Context => theme.fg_muted,
            _ => theme.fg,
        };
        div()
            .text_color(base)
            .child(StyledText::new(shown).with_highlights(highlights))
    }

    fn split_row(&self, row: &SplitRow<'_>, spans: [Option<&Spans>; 2]) -> AnyElement {
        let metrics = &self.metrics;
        div()
            .flex_none()
            .w_full()
            .h(metrics.line_height_compact())
            .flex()
            .child(self.half(row.left, true, spans[0]))
            .child(self.half(row.right, false, spans[1]))
            .into_any_element()
    }

    /// One side of a split row; nothing where the other side has a line the
    /// side lacks.
    fn half(&self, line: Option<&diff::Line>, old: bool, spans: Option<&Spans>) -> AnyElement {
        let theme = &self.theme;
        let mut half = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .overflow_hidden()
            .whitespace_nowrap();
        if !old {
            half = half.border_l_1().border_color(theme.border);
        }
        match line {
            Some(line) => half
                .when_some(self.tint(line.kind), Styled::bg)
                .child(self.gutter(if old { line.old } else { line.new }))
                .child(self.code_text(line.kind, "", &line.text, spans)),
            None => half.bg(theme.surface),
        }
        .into_any_element()
    }
}

fn totals(files: &[Combined<'_>]) -> Totals {
    Totals {
        files: files.len(),
        added: files.iter().map(|file| file.added).sum(),
        removed: files.iter().map(|file| file.removed).sum(),
    }
}

/// `+added −removed`, each in its colour.
fn counts(
    theme: &muxy_ui::theme::Theme,
    metrics: muxy_ui::theme::Metrics,
    added: usize,
    removed: usize,
) -> AnyElement {
    div()
        .flex_none()
        .flex()
        .gap(metrics.spacing2())
        .text_size(metrics.font_caption())
        .child(
            div()
                .text_color(theme.diff_add)
                .child(SharedString::from(format!("+{added}"))),
        )
        .child(
            div()
                .text_color(theme.diff_remove)
                .child(SharedString::from(format!("\u{2212}{removed}"))),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::super::Phase;
    use super::*;
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use muxy_app_core::{ProjectId, ServerId, ThreadPane};
    use muxy_protocol::{
        AgentProvider, PromptEvent, SessionId, ThreadEvent, ThreadRecord, TurnDiffEvent,
        TurnFinishedEvent, TurnOutcome, TurnStartedEvent,
    };
    use muxy_ui::theme::{Metrics, Theme};
    use std::cell::RefCell;

    type Opened = Rc<RefCell<Vec<(std::path::PathBuf, Option<u32>)>>>;

    const FIRST: &str = "\
diff --git a/src/parser.rs b/src/parser.rs
--- a/src/parser.rs
+++ b/src/parser.rs
@@ -1,3 +1,4 @@
 one
-two
+TWO
+three
diff --git a/tests/parser_test.rs b/tests/parser_test.rs
new file mode 100644
--- /dev/null
+++ b/tests/parser_test.rs
@@ -0,0 +1,3 @@
+a
+b
+c
";
    const SECOND: &str = "\
diff --git a/src/parser.rs b/src/parser.rs
--- a/src/parser.rs
+++ b/src/parser.rs
@@ -4,2 +4,3 @@
 four
+five
 six
diff --git a/src/lex.rs b/src/lex.rs
--- a/src/lex.rs
+++ b/src/lex.rs
@@ -1 +1 @@
-old
+new
";

    fn record(seq: u64, event: ThreadEvent) -> ThreadRecord {
        ThreadRecord {
            seq,
            time: 0,
            event,
        }
    }

    /// Two turns: the first changes a source file and a test, the second two
    /// source files, one of them the first turn's.
    fn two_turns() -> Vec<ThreadRecord> {
        let prompt = |seq, text: &str| {
            record(
                seq,
                ThreadEvent::Prompt(PromptEvent {
                    text: text.into(),
                    images: Vec::new(),
                    steer: false,
                    from: None,
                }),
            )
        };
        let finished = |seq| {
            record(
                seq,
                ThreadEvent::TurnFinished(TurnFinishedEvent {
                    outcome: TurnOutcome::Completed,
                }),
            )
        };
        let diff = |seq, diff: &str| {
            record(
                seq,
                ThreadEvent::TurnDiff(TurnDiffEvent { diff: diff.into() }),
            )
        };
        let started = |seq| record(seq, ThreadEvent::TurnStarted(TurnStartedEvent {}));
        // Numbered from 11, so older records can come before them.
        [
            prompt(1, "make the parser faster please"),
            started(2),
            diff(3, FIRST),
            finished(4),
            prompt(5, "now the lexer"),
            started(6),
            diff(7, SECOND),
            finished(8),
        ]
        .into_iter()
        .map(|mut record| {
            record.seq += 10;
            record
        })
        .collect()
    }

    fn leak(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    fn window(cx: &mut TestAppContext) -> (Entity<ThreadView>, &mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/work/app"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update(cx, |view, _| {
            view.take_records(two_turns());
        });
        (view, cx)
    }

    /// Draws the window again, which the tests' own clock doesn't.
    fn redraw(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        redraw(cx);
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        redraw(cx);
    }

    fn paths(view: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.update(cx, |view, _| {
            view.diff_files()
                .iter()
                .map(|file| file.path.to_owned())
                .collect()
        })
    }

    #[gpui::test]
    fn the_header_button_and_the_shortcut_toggle_the_panel(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        cx.update(|_, cx| {
            crate::views::workspace::bind_keys(&muxy_app_core::settings::Keymap::default(), cx);
        });
        redraw(cx);
        assert!(cx.debug_bounds("thread-diff-panel").is_none());
        click(cx, "thread-diff-toggle");
        assert!(cx.debug_bounds("thread-diff-panel").is_some());
        // GPUI keeps the bounds of elements once drawn, so what closes is
        // read from the view.
        view.read_with(cx, |view, _| assert!(view.diff_panel.open));
        click(cx, "thread-diff-close");
        view.read_with(cx, |view, _| assert!(!view.diff_panel.open));
        // The key works from the message box.
        view.update_in(cx, |view, window, cx| {
            view.input_focus(cx).focus(window, cx);
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-b"
        } else {
            "ctrl-alt-d"
        });
        redraw(cx);
        assert!(view.read_with(cx, |view, _| view.diff_panel.open));
        assert!(cx.debug_bounds("thread-diff-panel").is_some());
    }

    /// A draft has no turns to show: the button is not there, and the key
    /// opens nothing.
    #[gpui::test]
    fn a_draft_has_no_diff_panel(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/work/app"),
                ThreadPane::new(AgentProvider::Codex),
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update(cx, |view, cx| {
            assert!(matches!(view.phase, Phase::Draft));
            view.toggle_diff_panel(cx);
            assert!(!view.diff_panel.open, "a draft stays off the panel");
        });
        redraw(cx);
        assert!(cx.debug_bounds("thread-diff-toggle").is_none());
        assert!(cx.debug_bounds("thread-diff-panel").is_none());
    }

    #[gpui::test]
    fn the_turn_picker_switches_between_latest_earlier_and_all_turns(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        click(cx, "thread-diff-toggle");
        // The latest turn is shown at first.
        assert_eq!(paths(&view, cx), ["src/parser.rs", "src/lex.rs"]);
        view.update(cx, |view, _| {
            assert_eq!(
                totals(&view.diff_files()),
                Totals {
                    files: 2,
                    added: 2,
                    removed: 1
                }
            );
            assert_eq!(
                view.transcript.turns()[0].hint,
                "make the parser faster please"
            );
            assert_eq!(view.scope_label().as_ref(), "Latest turn");
        });
        // An earlier turn, named by its number and prompt.
        click(cx, "thread-diff-picker");
        let first = view.read_with(cx, |view, _| view.transcript.turns()[0].seq);
        assert!(cx.debug_bounds("thread-diff-scope-latest").is_some());
        assert!(cx.debug_bounds("thread-diff-scope-all").is_some());
        let latest = view.read_with(cx, |view, _| view.transcript.turns()[1].seq);
        assert!(
            cx.debug_bounds(leak(format!("thread-diff-scope-{first}")))
                .is_some()
        );
        assert!(
            cx.debug_bounds(leak(format!("thread-diff-scope-{latest}")))
                .is_none(),
            "the latest turn is not listed twice"
        );
        view.update(cx, |view, cx| view.set_scope(Scope::Turn(first), cx));
        assert_eq!(paths(&view, cx), ["src/parser.rs", "tests/parser_test.rs"]);
        view.update(cx, |view, _| {
            assert_eq!(
                totals(&view.diff_files()),
                Totals {
                    files: 2,
                    added: 5,
                    removed: 1
                }
            );
            assert_eq!(
                view.scope_label().as_ref(),
                "Turn 1 · make the parser faster please"
            );
        });
        // All turns: each file once, its counts from both turns.
        click(cx, "thread-diff-picker");
        click(cx, "thread-diff-scope-all");
        assert_eq!(
            paths(&view, cx),
            ["src/parser.rs", "tests/parser_test.rs", "src/lex.rs"]
        );
        view.update(cx, |view, _| {
            let files = view.diff_files();
            assert_eq!((files[0].added, files[0].removed), (3, 1));
            assert_eq!(
                files[0].parts.len(),
                2,
                "one part per turn, not merged hunks"
            );
            assert_eq!(totals(&view.diff_files()).files, 3);
            assert!(!view.diff_panel.picking);
        });
        click(cx, "thread-diff-picker");
        click(cx, "thread-diff-scope-latest");
        assert_eq!(paths(&view, cx), ["src/parser.rs", "src/lex.rs"]);
    }

    #[gpui::test]
    fn hiding_test_files_drops_them_from_the_list_and_the_counts(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        click(cx, "thread-diff-toggle");
        view.update(cx, |view, cx| view.set_scope(Scope::All, cx));
        assert_eq!(
            view.read_with(cx, |view, _| totals(&view.diff_files()).files),
            3
        );
        click(cx, "thread-diff-hide-tests");
        assert_eq!(paths(&view, cx), ["src/parser.rs", "src/lex.rs"]);
        view.update(cx, |view, _| {
            assert_eq!(
                totals(&view.diff_files()),
                Totals {
                    files: 2,
                    added: 4,
                    removed: 2
                }
            );
        });
        click(cx, "thread-diff-hide-tests");
        assert_eq!(
            view.read_with(cx, |view, _| totals(&view.diff_files()).files),
            3
        );
    }

    #[gpui::test]
    fn a_file_shows_stacked_or_side_by_side(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        click(cx, "thread-diff-toggle");
        assert!(cx.debug_bounds("thread-diff-stacked").is_some());
        assert!(cx.debug_bounds("thread-diff-split").is_none());
        click(cx, "thread-diff-layout");
        assert!(cx.debug_bounds("thread-diff-split").is_some());
        // Selecting another file shows it, in the same layout.
        click(cx, "thread-diff-file-1");
        view.update(cx, |view, _| {
            assert_eq!(view.diff_panel.file.as_deref(), Some("src/lex.rs"));
            assert_eq!(view.diff_panel.layout, Layout::Split);
        });
        click(cx, "thread-diff-layout");
        view.read_with(cx, |view, _| {
            assert_eq!(view.diff_panel.layout, Layout::Stacked);
        });
    }

    #[gpui::test]
    fn open_in_editor_asks_for_the_file_at_its_first_change(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        let opened: Opened = Rc::default();
        let sink = Rc::clone(&opened);
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ThreadViewEvent, _| {
                if let ThreadViewEvent::OpenFile { path, line } = event {
                    sink.borrow_mut().push((path.clone(), *line));
                }
            })
            .detach();
        });
        click(cx, "thread-diff-toggle");
        click(cx, "thread-diff-file-0");
        click(cx, "thread-diff-open-editor");
        assert_eq!(
            *opened.borrow(),
            [(std::path::PathBuf::from("/work/app/src/parser.rs"), Some(5))]
        );
    }

    #[gpui::test]
    fn an_inline_turn_diff_opens_the_panel_at_its_turn(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        let (first_entry, first_seq) = view.read_with(cx, |view, _| {
            let turn = &view.transcript.turns()[0];
            (turn.entry, turn.seq)
        });
        // Unfold the work run holding the first turn's diff, and click.
        view.update(cx, |view, cx| {
            let work = *view.transcript.work(first_entry).expect("work");
            view.toggle_work(work.first, work.last, cx);
            view.toggle(first_entry, cx);
        });
        click(cx, leak(format!("thread-diff-open-{first_entry}")));
        view.read_with(cx, |view, _| {
            assert!(view.diff_panel.open);
            assert_eq!(view.diff_panel.scope, Scope::Turn(first_seq));
        });
        assert_eq!(paths(&view, cx), ["src/parser.rs", "tests/parser_test.rs"]);
        // An entry that is no turn's diff opens nothing.
        view.update(cx, |view, cx| {
            view.diff_panel.open = false;
            view.open_diff_panel_at(0, None, cx);
            assert!(!view.diff_panel.open);
        });
    }

    #[gpui::test]
    fn a_narrow_pane_gives_the_panel_its_whole_width(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        view.update(cx, |view, _| {
            assert!(!view.diff_panel_is_full(), "unmeasured counts as wide");
            view.diff_panel.width.set(500.0);
            assert!(view.diff_panel_is_full());
            view.diff_panel.width.set(1200.0);
            assert!(!view.diff_panel_is_full());
        });
    }

    #[gpui::test]
    fn the_scope_follows_its_turn_across_earlier_history(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        let first = view.read_with(cx, |view, _| view.transcript.turns()[0].seq);
        view.update(cx, |view, cx| {
            view.set_scope(Scope::Turn(first), cx);
            // Older records arrive: the turn keeps its record number.
            let mut older = vec![record(
                5,
                ThreadEvent::TurnDiff(TurnDiffEvent {
                    diff: "--- a/old\n+++ b/old\n@@ -1 +1 @@\n-a\n+b\n".into(),
                }),
            )];
            older.extend(view.records.clone());
            view.records = older;
            view.rebuild(Vec::new(), Vec::new());
            assert_eq!(view.scoped_turns()[0].seq, first);
            assert_eq!(view.scoped_turns()[0].number, 2);
        });
    }

    #[gpui::test]
    fn a_claude_turn_built_from_file_diffs_fills_the_panel(cx: &mut TestAppContext) {
        let (view, cx) = window(cx);
        let change = |item: &str, path: &str, line: &str| {
            ThreadEvent::FilesChanged(muxy_protocol::FilesChanged {
                item: item.into(),
                changes: vec![muxy_protocol::FileChange {
                    path: path.into(),
                    kind: muxy_protocol::FileChangeKind::Update,
                    diff: Some(format!(
                        "--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,1 @@\n-old\n+{line}\n"
                    )),
                }],
            })
        };
        view.update(cx, |view, _| {
            view.take_records(vec![
                record(
                    31,
                    ThreadEvent::Prompt(PromptEvent {
                        text: "tidy the cli".into(),
                        images: Vec::new(),
                        steer: false,
                        from: None,
                    }),
                ),
                record(32, ThreadEvent::TurnStarted(TurnStartedEvent {})),
                record(33, change("e1", "src/cli.rs", "a")),
                record(34, change("e2", "src/cli.rs", "b")),
                record(
                    35,
                    ThreadEvent::TurnFinished(TurnFinishedEvent {
                        outcome: TurnOutcome::Completed,
                    }),
                ),
            ]);
        });
        let (entry, seq) = view.read_with(cx, |view, _| {
            assert_eq!(view.transcript.turns().len(), 3);
            let turn = &view.transcript.turns()[2];
            (turn.entry, turn.seq)
        });
        assert_eq!(seq, 33);
        view.update(cx, |view, cx| {
            view.open_diff_panel_at(entry, None, cx);
            assert_eq!(view.diff_panel.scope, Scope::Turn(33));
        });
        assert_eq!(paths(&view, cx), ["src/cli.rs"]);
        view.read_with(cx, |view, _| {
            let turn = view.scoped_turns()[0];
            assert_eq!(turn.files()[0].hunks.len(), 2);
        });
    }
}
