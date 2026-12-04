//! Find in a thread: the matches of a query in what the transcript shows
//! of the messages, and which of them is the current one.
//!
//! The search runs over the text as drawn (Markdown markers taken out), in
//! the order the blocks are drawn, so the drawing can number the matches it
//! meets the same way and mark the current one.

use std::ops::Range;

use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, HighlightStyle, InteractiveElement,
    IntoElement, ParentElement, SharedString, Styled, Subscription, Window, div, px,
};
use muxy_ui::components::IconButton;
use muxy_ui::icon::Icon;
use muxy_ui::l10n::tr_key;
use muxy_ui::text_input::{InputEvent, InputStyle, SEARCH_CONTEXT, TextInput};
use muxy_ui::tr;

use super::transcript::{self, Block, Entry, Line, PromptPart};
use super::{FindPrevious, ThreadView};

/// Matches kept; a query this common marks nothing useful past it.
const MAX_MATCHES: usize = 5000;

/// One match of the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Match {
    /// The entry of the transcript it is in.
    pub(super) entry: usize,
    /// Its place among the entry's matches, in drawing order.
    pub(super) nth: usize,
    /// The block of the entry's searchable texts, and the bytes of it.
    pub(super) block: usize,
    pub(super) range: Range<usize>,
}

/// What a query was last searched in: the number of entries and the length
/// of their searchable text. Equal stamps mean the same text.
pub(super) type Stamp = (usize, usize);

/// The texts of an entry as drawn: what the user can read and select in a
/// prompt or a reply. Other entries are not searched.
pub(super) fn texts(entry: &Entry) -> Vec<String> {
    match entry {
        Entry::Prompt(text) => transcript::prompt_parts(text)
            .into_iter()
            .map(|part| match part {
                PromptPart::Quote(text) | PromptPart::Text(text) => text,
            })
            .collect(),
        Entry::Reply(text) => {
            let mut texts = Vec::new();
            for block in transcript::blocks(text) {
                match block {
                    Block::Prose(prose) => {
                        for line in transcript::lines(prose) {
                            match line {
                                Line::Heading(_, text)
                                | Line::Bullet(_, text)
                                | Line::Numbered(_, _, text)
                                | Line::Quote(text)
                                | Line::Text(text) => texts.push(transcript::inline(text).0),
                                Line::Rule | Line::Blank => {}
                            }
                        }
                    }
                    Block::Code(code) => {
                        texts.push(super::first_lines(code, super::MAX_LINES).0.to_owned());
                    }
                }
            }
            texts
        }
        _ => Vec::new(),
    }
}

/// Tells whether the searchable text changed, without building it.
pub(super) fn stamp(entries: &[Entry]) -> Stamp {
    (entries.len(), entries.iter().map(text_len).sum())
}

/// The length of the text an entry is searched in; what tells that it grew.
fn text_len(entry: &Entry) -> usize {
    match entry {
        Entry::Prompt(text) | Entry::Reply(text) => text.len(),
        _ => 0,
    }
}

/// A letter as the search compares it: lowercase, one character for one.
fn fold(letter: char) -> char {
    letter.to_lowercase().next().unwrap_or(letter)
}

/// The byte ranges of `query` in `text`, ignoring case, not overlapping.
pub(super) fn occurrences(text: &str, query: &str) -> Vec<Range<usize>> {
    let needle: Vec<char> = query.chars().map(fold).collect();
    let mut found = Vec::new();
    if needle.is_empty() {
        return found;
    }
    let mut resume = 0;
    for (start, _) in text.char_indices() {
        if start < resume {
            continue;
        }
        let mut letters = text[start..].char_indices();
        let mut end = start;
        let all = needle.iter().all(|&want| match letters.next() {
            Some((at, c)) if fold(c) == want => {
                end = start + at + c.len_utf8();
                true
            }
            _ => false,
        });
        if all {
            found.push(start..end);
            resume = end;
        }
    }
    found
}

/// What the search keeps of one entry: its text as searched, the length it
/// was taken at, and the matches of the query in it.
#[derive(Debug, Default)]
struct Cached {
    len: usize,
    blocks: Vec<String>,
    found: Vec<Match>,
    /// Whether `found` is of the current query.
    searched: bool,
}

/// The query, its matches and the current one.
#[derive(Debug, Default)]
pub(super) struct Finder {
    query: String,
    matches: Vec<Match>,
    current: Option<usize>,
    stamp: Stamp,
    /// Per entry, so a message that did not change is neither read nor
    /// searched again while another streams.
    cache: Vec<Cached>,
    /// More matches than `MAX_MATCHES` were found.
    capped: bool,
}

impl Finder {
    pub(super) fn query(&self) -> &str {
        &self.query
    }

    pub(super) fn total(&self) -> usize {
        self.matches.len()
    }

    pub(super) fn current(&self) -> Option<&Match> {
        self.current.and_then(|at| self.matches.get(at))
    }

    /// Searches `query` anew; the first match is the current one.
    pub(super) fn set_query(&mut self, query: &str, entries: &[Entry]) {
        query.clone_into(&mut self.query);
        for cached in &mut self.cache {
            cached.searched = false;
        }
        self.stamp = stamp(entries);
        self.collect(entries);
        self.current = (!self.matches.is_empty()).then_some(0);
    }

    /// Searches again after the messages changed, keeping the current match
    /// on its message when it can. Does nothing when they did not.
    pub(super) fn refresh(&mut self, entries: &[Entry]) -> bool {
        let now = stamp(entries);
        if now == self.stamp {
            return false;
        }
        self.stamp = now;
        let before = self.current().map(|found| (found.entry, found.nth));
        self.collect(entries);
        self.current = match before {
            _ if self.matches.is_empty() => None,
            None => Some(0),
            Some((entry, nth)) => Some(
                self.matches
                    .iter()
                    .position(|found| found.entry == entry && found.nth == nth)
                    .or_else(|| self.matches.iter().position(|found| found.entry == entry))
                    .or_else(|| self.matches.iter().position(|found| found.entry > entry))
                    .unwrap_or(self.matches.len() - 1),
            ),
        };
        true
    }

    /// Reads and searches the entries that are new or grew, and lists the
    /// matches of all.
    fn collect(&mut self, entries: &[Entry]) {
        self.cache.truncate(entries.len());
        self.cache.resize_with(entries.len(), Cached::default);
        self.matches.clear();
        self.capped = false;
        for (index, (entry, cached)) in entries.iter().zip(&mut self.cache).enumerate() {
            let len = text_len(entry);
            if cached.len != len {
                cached.len = len;
                cached.blocks = texts(entry);
                cached.searched = false;
            }
            if !cached.searched {
                cached.found = search_entry(index, &cached.blocks, &self.query);
                cached.searched = true;
            }
            let room = MAX_MATCHES - self.matches.len();
            if cached.found.len() > room {
                self.capped = true;
            }
            self.matches.extend(cached.found.iter().take(room).cloned());
        }
    }

    /// Older messages were put before these: entries moved up by `by`.
    pub(super) fn shift(&mut self, by: usize) {
        for found in &mut self.matches {
            found.entry += by;
        }
        self.cache.clear();
        self.stamp = (usize::MAX, 0);
    }

    /// The entries were built again: what was read of them is stale.
    pub(super) fn forget(&mut self) {
        self.cache.clear();
        self.stamp = (usize::MAX, 0);
    }

    /// Moves to the next match, from the last to the first.
    pub(super) fn next(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        self.current = Some(self.current.map_or(0, |at| (at + 1) % self.matches.len()));
    }

    /// Moves to the previous match, from the first to the last.
    pub(super) fn previous(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        let last = self.matches.len() - 1;
        self.current = Some(
            self.current
                .map_or(last, |at| at.checked_sub(1).unwrap_or(last)),
        );
    }

    /// "2 of 5", "No results", or nothing without a query.
    pub(super) fn count_text(&self) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        let number = |count: usize| i64::try_from(count).unwrap_or(i64::MAX);
        match self.current {
            Some(at) if self.capped => {
                tr!("%lld of %lld+", number(at + 1), number(self.total())).into()
            }
            Some(at) => tr!("%lld of %lld", number(at + 1), number(self.total())).into(),
            None => tr!("No results").into(),
        }
    }
}

/// The matches of `query` in the texts of entry `entry`, numbered through
/// its blocks in drawing order.
fn search_entry(entry: usize, blocks: &[String], query: &str) -> Vec<Match> {
    let mut matches = Vec::new();
    for (block, text) in blocks.iter().enumerate() {
        for range in occurrences(text, query) {
            // One past the cap, so that a collection can tell it was cut.
            if matches.len() > MAX_MATCHES {
                return matches;
            }
            matches.push(Match {
                entry,
                nth: matches.len(),
                block,
                range,
            });
        }
    }
    matches
}

/// The find bar of a thread: its text field and what it found.
pub(super) struct FindBar {
    pub(super) input: Entity<TextInput>,
    pub(super) finder: Finder,
    _subscription: Subscription,
}

/// The group the hover of message `entry` shows its buttons by.
pub(super) fn group(entry: usize) -> SharedString {
    SharedString::from(format!("thread-message-{entry}"))
}

impl ThreadView {
    /// Opens the find bar, or selects its text when it is open, and goes to
    /// the text field.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_draft() {
            return;
        }
        if let Some(bar) = &self.thread_find {
            bar.input.update(cx, TextInput::select_all_text);
            bar.input.focus_handle(cx).focus(window);
            return;
        }
        let input = cx.new(|cx| {
            TextInput::new(InputStyle::compact(&self.theme, &self.metrics), cx)
                .with_placeholder_key(tr_key!("Find in thread…"))
                .with_key_context(SEARCH_CONTEXT)
        });
        let subscription =
            cx.subscribe_in(&input, window, |view, _, event, window, cx| match event {
                InputEvent::Changed => view.find_query_changed(cx),
                InputEvent::Submitted => view.step_find(false, cx),
                InputEvent::Cancelled => view.close_find(window, cx),
            });
        input.focus_handle(cx).focus(window);
        self.thread_find = Some(FindBar {
            input,
            finder: Finder::default(),
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Closes the find bar and goes back to the message box.
    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thread_find = None;
        self.find_seen.set(None);
        self.input_focus(cx).focus(window);
        cx.notify();
    }

    fn find_query_changed(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.thread_find else {
            return;
        };
        let query = bar.input.read(cx).text().to_owned();
        bar.finder.set_query(&query, self.transcript.entries());
        self.reveal_find();
        cx.notify();
    }

    /// Goes to the next match, or the previous one.
    pub(super) fn step_find(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.thread_find else {
            return;
        };
        if previous {
            bar.finder.previous();
        } else {
            bar.finder.next();
        }
        self.reveal_find();
        cx.notify();
    }

    /// Scrolls the message of the current match into view.
    fn reveal_find(&self) {
        if let Some(found) = self
            .thread_find
            .as_ref()
            .and_then(|bar| bar.finder.current())
        {
            self.list.scroll_to_reveal_item(found.entry);
        }
    }

    /// Searches again when messages arrived or grew, while the bar is open,
    /// and shows the current match when it had to move to another message.
    pub(super) fn refresh_find(&mut self) {
        let Some(bar) = &mut self.thread_find else {
            return;
        };
        let before = bar.finder.current().map(|found| found.entry);
        if bar.finder.refresh(self.transcript.entries())
            && bar.finder.current().map(|found| found.entry) != before
        {
            self.reveal_find();
        }
    }

    /// The highlights of the find in the next searchable text of the entry
    /// being drawn, which the drawing meets in the order the search reads
    /// them. The current match stands out.
    pub(super) fn find_marks(&self, text: &str) -> Vec<(Range<usize>, HighlightStyle)> {
        let (Some(bar), Some((entry, seen))) = (&self.thread_find, self.find_seen.get()) else {
            return Vec::new();
        };
        let found = occurrences(text, bar.finder.query());
        if found.is_empty() {
            return Vec::new();
        }
        self.find_seen.set(Some((entry, seen + found.len())));
        let current = bar
            .finder
            .current()
            .filter(|found| found.entry == entry)
            .map(|found| found.nth);
        let others = self.theme.warning.opacity(0.3);
        let this = self.theme.warning.opacity(0.75);
        found
            .into_iter()
            .enumerate()
            .map(|(at, range)| {
                let color = if current == Some(seen + at) {
                    this
                } else {
                    others
                };
                (
                    range,
                    HighlightStyle {
                        background_color: Some(color),
                        ..HighlightStyle::default()
                    },
                )
            })
            .collect()
    }

    /// The bar above the transcript: the text field, the count, and the
    /// buttons that step through the matches and close it.
    pub(super) fn find_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bar = self.thread_find.as_ref()?;
        let (theme, metrics) = (&self.theme, self.metrics);
        let button = |id: &'static str, icon, tip: SharedString| {
            IconButton::new(
                id,
                icon,
                metrics.icon_sm(),
                metrics.control_medium(),
                theme.fg_muted,
                theme.fg,
            )
            .tooltip(tip, theme.surface, theme.fg, theme.border, theme.bg)
        };
        Some(
            div()
                .id("thread-find")
                .debug_selector(|| "thread-find".into())
                .key_context("ThreadFind")
                .on_action(cx.listener(|view, _: &FindPrevious, _, cx| view.step_find(true, cx)))
                .flex()
                .flex_none()
                .items_center()
                .gap(metrics.spacing2())
                .p(metrics.spacing2())
                .bg(theme.surface)
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px(metrics.spacing2())
                        .child(bar.input.clone()),
                )
                .child(
                    div()
                        .max_w(metrics.scaled(140.0))
                        .truncate()
                        .text_size(metrics.font_caption())
                        .text_color(theme.fg_muted)
                        .child(SharedString::from(bar.finder.count_text())),
                )
                .child(
                    button(
                        "thread-find-previous",
                        Icon::ChevronUp,
                        tr!("Previous match"),
                    )
                    .on_click(cx.listener(|view, _, _, cx| view.step_find(true, cx))),
                )
                .child(
                    button("thread-find-next", Icon::ChevronDown, tr!("Next match"))
                        .on_click(cx.listener(|view, _, _, cx| view.step_find(false, cx))),
                )
                .child(
                    button("thread-find-close", Icon::X, tr!("Close search"))
                        .on_click(cx.listener(|view, _, window, cx| view.close_find(window, cx))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(texts: &[&str]) -> Vec<Entry> {
        texts
            .iter()
            .map(|text| Entry::Reply((*text).to_owned()))
            .collect()
    }

    fn finder(query: &str, texts: &[&str]) -> Finder {
        let mut finder = Finder::default();
        finder.set_query(query, &stack(texts));
        finder
    }

    fn at(finder: &Finder) -> Option<(usize, usize)> {
        finder.current().map(|found| (found.entry, found.nth))
    }

    #[test]
    fn matches_come_from_every_message_in_order_ignoring_case() {
        let finder = finder("fox", &["The Fox runs", "nothing", "a FOX and a fox"]);
        assert_eq!(finder.total(), 3);
        assert_eq!(at(&finder), Some((0, 0)));
        let places: Vec<_> = finder.matches.iter().map(|m| (m.entry, m.nth)).collect();
        assert_eq!(places, [(0, 0), (2, 0), (2, 1)]);
        assert_eq!(finder.matches[0].range, 4..7);
    }

    #[test]
    fn an_empty_query_matches_nothing() {
        let finder = finder("", &["anything"]);
        assert_eq!(finder.total(), 0);
        assert_eq!(finder.current(), None);
        assert_eq!(finder.count_text(), "");
    }

    #[test]
    fn next_and_previous_wrap_around_the_ends() {
        let mut finder = finder("a", &["a", "a", "a"]);
        finder.next();
        finder.next();
        assert_eq!(at(&finder), Some((2, 0)));
        finder.next();
        assert_eq!(at(&finder), Some((0, 0)));
        finder.previous();
        assert_eq!(at(&finder), Some((2, 0)));
        finder.previous();
        assert_eq!(at(&finder), Some((1, 0)));
    }

    #[test]
    fn stepping_without_matches_does_nothing() {
        let mut finder = finder("zzz", &["a"]);
        finder.next();
        finder.previous();
        assert_eq!(finder.current(), None);
        assert_eq!(finder.count_text(), "No results");
    }

    #[test]
    fn the_count_reads_position_of_total() {
        let mut finder = finder("o", &["o", "o o"]);
        assert_eq!(finder.count_text(), "1 of 3");
        finder.previous();
        assert_eq!(finder.count_text(), "3 of 3");
    }

    #[test]
    fn matches_in_several_blocks_of_a_message_are_numbered_through_them() {
        let entries = stack(&["x", "one cat\n\n```\nno\n```\n\ncat cat"]);
        let mut finder = Finder::default();
        finder.set_query("CAT", &entries);
        let found: Vec<_> = finder
            .matches
            .iter()
            .map(|m| (m.entry, m.nth, m.block, m.range.clone()))
            .collect();
        assert_eq!(found, [(1, 0, 0, 4..7), (1, 1, 2, 0..3), (1, 2, 2, 4..7)]);
    }

    #[test]
    fn streaming_keeps_the_current_match_on_its_message() {
        let mut finder = finder("go", &["go", "go go"]);
        finder.next();
        finder.next();
        assert_eq!(at(&finder), Some((1, 1)));
        // A new message and more text in the first arrive.
        assert!(finder.refresh(&stack(&["go go go", "go go", "go"])));
        assert_eq!(at(&finder), Some((1, 1)));
        assert_eq!(finder.total(), 6);
        // Nothing changed: nothing searched.
        assert!(!finder.refresh(&stack(&["go go go", "go go", "go"])));
    }

    #[test]
    fn a_vanished_match_falls_back_on_its_message_or_the_next_one() {
        let mut finder = finder("x", &["x", "x x"]);
        finder.next();
        finder.next();
        assert_eq!(at(&finder), Some((1, 1)));
        assert!(finder.refresh(&stack(&["x", "x"])));
        assert_eq!(at(&finder), Some((1, 0)));
        assert!(finder.refresh(&stack(&["x", "yy"])));
        assert_eq!(at(&finder), Some((0, 0)));
        assert!(finder.refresh(&stack(&["yyy", "yy"])));
        assert_eq!(finder.current(), None);
    }

    #[test]
    fn matches_arriving_after_none_start_at_the_first() {
        let mut finder = finder("late", &["early"]);
        assert_eq!(finder.current(), None);
        assert!(finder.refresh(&stack(&["early", "late"])));
        assert_eq!(at(&finder), Some((1, 0)));
    }

    #[test]
    fn older_messages_loading_in_front_move_the_current_match_with_its_message() {
        let mut finder = finder("a", &["a", "a"]);
        finder.next();
        finder.shift(2);
        assert_eq!(at(&finder), Some((3, 0)));
        assert!(finder.refresh(&stack(&["", "", "a", "a"])));
        assert_eq!(at(&finder), Some((3, 0)));
    }

    #[test]
    fn ranges_are_bytes_of_the_text_and_survive_wide_letters() {
        assert_eq!(occurrences("É é É", "é"), [0..2, 3..5, 6..8]);
        assert_eq!(occurrences("日本語 日本", "日本"), [0..6, 10..16]);
        assert_eq!(occurrences("aaaa", "aa"), [0..2, 2..4]);
        assert_eq!(occurrences("abc", "abcd"), Vec::<Range<usize>>::new());
    }

    #[test]
    fn replies_are_searched_as_drawn_without_their_markdown() {
        let reply = Entry::Reply(
            "# Title\n\nSome **bold** text\n\n```rust\nlet bold = 1;\n```\n- item bold".to_owned(),
        );
        assert_eq!(
            texts(&reply),
            ["Title", "Some bold text", "let bold = 1;", "item bold"]
        );
        let mut finder = Finder::default();
        let entries = [Entry::Prompt("> quoted bold\nask".to_owned()), reply];
        finder.set_query("bold", &entries);
        let places: Vec<_> = finder.matches.iter().map(|m| (m.entry, m.nth)).collect();
        assert_eq!(places, [(0, 0), (1, 0), (1, 1), (1, 2)]);
    }

    #[test]
    fn tool_and_other_rows_are_not_searched() {
        let entries = [Entry::Notice(transcript::Tone::Info, "find me".to_owned())];
        let mut finder = Finder::default();
        finder.set_query("find", &entries);
        assert_eq!(finder.total(), 0);
    }

    #[test]
    fn a_growing_last_message_leaves_the_texts_of_the_others_as_read() {
        let mut entries = stack(&["fox one", "fox two", "fox"]);
        let mut finder = Finder::default();
        finder.set_query("fox", &entries);
        assert_eq!(finder.total(), 3);
        // Make the cache tell which entries are read again.
        finder.cache[0].blocks = vec!["fox sentinel".to_owned()];
        finder.cache[1].blocks = vec!["fox sentinel".to_owned()];
        entries[2] = Entry::Reply("fox fox fox".to_owned());
        assert!(finder.refresh(&entries));
        assert_eq!(finder.cache[0].blocks, ["fox sentinel"]);
        assert_eq!(finder.cache[1].blocks, ["fox sentinel"]);
        assert_eq!(finder.cache[2].blocks, ["fox fox fox"]);
        let places: Vec<_> = finder.matches.iter().map(|m| (m.entry, m.nth)).collect();
        assert_eq!(places, [(0, 0), (1, 0), (2, 0), (2, 1), (2, 2)]);
        // A new query searches the same texts again.
        finder.set_query("sentinel", &entries);
        assert_eq!(finder.total(), 2);
        assert_eq!(finder.cache[0].blocks, ["fox sentinel"]);
    }

    #[test]
    fn a_query_with_more_matches_than_kept_counts_with_a_plus() {
        let many = "a ".repeat(MAX_MATCHES + 10);
        let capped = finder("a", &[&many]);
        assert_eq!(capped.total(), MAX_MATCHES);
        assert_eq!(capped.count_text(), "1 of 5000+");
        let exact = "a ".repeat(MAX_MATCHES);
        assert_eq!(finder("a", &[&exact]).count_text(), "1 of 5000");
    }
}
