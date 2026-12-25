//! A reply's Markdown as blocks ready to draw: prose lines, fenced code and
//! GFM tables, with their inline styles and links.
//!
//! A [`Document`] keeps what it parsed: while a reply streams, only its last
//! two blocks are read again, so finished code keeps its colours.

use std::cell::OnceCell;
use std::rc::Rc;

use super::highlight::{self, Lang, Spans};
use super::inline::{Rich, inline};

/// The most rows a table draws, its header among them.
const MAX_ROWS: usize = 100;
/// The most lines and table cells one entry draws, whatever its blocks: a
/// short text can ask for thousands of elements a frame.
pub(crate) const MAX_ENTRY_LINES: usize = 2_000;
const MAX_ENTRY_CELLS: usize = 2_000;
/// The most columns and cells a table has; a larger one shows as written.
const MAX_COLUMNS: usize = 64;
const MAX_CELLS: usize = 10_000;

/// One line of prose, by how Markdown reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Line {
    /// `#` to `######`, with its level.
    Heading(usize, Rich),
    /// A list item: how deep it is nested, and its marker.
    Item(usize, Marker, Rich),
    /// A further line of the list item at this depth.
    Continuation(usize, Rich),
    /// `>`.
    Quote(Rich),
    /// `---`, `***` or `___`.
    Rule,
    Blank,
    Text(Rich),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    Bullet,
    /// The number as written.
    Number(String),
    /// `- [ ]` or `- [x]`, and whether it is done.
    Task(bool),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Align {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug)]
pub(crate) struct Code {
    /// The fence's language name, empty when it has none.
    pub(crate) lang: String,
    pub(crate) text: String,
    /// Read when first drawn.
    spans: OnceCell<Spans>,
}

impl Code {
    pub(crate) fn spans(&self) -> &Spans {
        self.spans.get_or_init(|| {
            Lang::named(&self.lang).map_or_default(|lang| highlight::highlight(lang, &self.text))
        })
    }
}

impl PartialEq for Code {
    fn eq(&self, other: &Self) -> bool {
        self.lang == other.lang && self.text == other.text
    }
}

impl Eq for Code {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Table {
    /// One for each column.
    pub(crate) align: Vec<Align>,
    /// The header row first. A row holds the cells it was written with, no
    /// more than there are columns.
    pub(crate) rows: Vec<Vec<Rich>>,
    /// The longest cell of each column, in characters.
    pub(crate) widths: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Block {
    Prose(Vec<Line>),
    Code(Code),
    Table(Table),
}

/// A parsed text.
#[derive(Debug, Default)]
pub(crate) struct Document {
    source: String,
    /// The text was still arriving.
    live: bool,
    /// Each block with the byte of the source it starts at.
    blocks: Vec<(usize, Rc<Block>)>,
}

impl Document {
    pub(crate) fn parse(source: &str) -> Self {
        let mut document = Self::default();
        document.update(source, false);
        document
    }

    /// Reads `source`, keeping the blocks that cannot have changed when it
    /// only grew. Appended text can change the last block, or join it to the
    /// one before (`-` after a blank line becoming a list item). `live` says
    /// the text is still arriving.
    pub(crate) fn update(&mut self, source: &str, live: bool) {
        if self.source == source && self.live == live {
            return;
        }
        self.live = live;
        let keep = if source.starts_with(&self.source) {
            self.blocks.len().saturating_sub(2)
        } else {
            0
        };
        // Blank lines before the first block are part of it.
        let from = self
            .blocks
            .get(keep)
            .filter(|_| keep > 0)
            .map_or(0, |(start, _)| *start);
        self.blocks.truncate(keep);
        self.blocks.extend(
            parse_blocks(&source[from..], live)
                .into_iter()
                .map(|(start, block)| (from + start, Rc::new(block))),
        );
        source.clone_into(&mut self.source);
    }

    pub(crate) fn blocks(&self) -> impl Iterator<Item = &Rc<Block>> {
        self.blocks.iter().map(|(_, block)| block)
    }
}

/// A code fence's opening line.
struct Fence<'a> {
    mark: char,
    len: usize,
    indent: usize,
    lang: &'a str,
}

fn fence(line: &str) -> Option<Fence<'_>> {
    let trimmed = line.trim_start();
    let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = trimmed.len() - trimmed.trim_start_matches(mark).len();
    let info = trimmed[len..].trim();
    // Backticks after the fence make the line inline code, not a fence.
    if len < 3 || (mark == '`' && info.contains('`')) {
        return None;
    }
    Some(Fence {
        mark,
        len,
        indent: line.len() - trimmed.len(),
        lang: info.split([' ', '{', ',']).next().unwrap_or_default(),
    })
}

impl Fence<'_> {
    fn closes(&self, line: &str) -> bool {
        let trimmed = line.trim();
        trimmed.len() >= self.len && trimmed.chars().all(|c| c == self.mark)
    }
}

/// The cells of a table row: split at `|`, but not an escaped one or one
/// inside backticks.
fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars().peekable();
    let mut code = false;
    let mut ended = false;
    while let Some(c) = chars.next() {
        ended = false;
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '`' => {
                // A lone backtick opens nothing.
                code = !code && chars.clone().any(|next| next == '`');
                cell.push(c);
            }
            '|' if !code => {
                cells.push(std::mem::take(&mut cell).trim().to_owned());
                ended = true;
            }
            _ => cell.push(c),
        }
    }
    if !ended {
        cells.push(cell.trim().to_owned());
    }
    cells
}

/// The columns a delimiter row (`|:--|--:|`) sets.
fn delimiter(line: &str) -> Option<Vec<Align>> {
    if !line.contains('|') {
        return None;
    }
    cells(line)
        .iter()
        .map(|cell| {
            let left = cell.starts_with(':');
            let right = cell.len() > 1 && cell.ends_with(':');
            let dashes = cell.trim_matches(':');
            (!dashes.is_empty() && dashes.chars().all(|c| c == '-')).then_some(
                match (left, right) {
                    (true, true) => Align::Center,
                    (false, true) => Align::Right,
                    _ => Align::Left,
                },
            )
        })
        .collect()
}

/// The columns of the table that starts at line `at`, and how many lines its
/// header and delimiter take. A table still arriving (`streaming`) is one from
/// its first `|`, so it never shows as text first.
fn table_head(lines: &[(usize, &str)], at: usize, streaming: bool) -> Option<(Vec<Align>, usize)> {
    let header = lines[at].1.trim();
    if !header.contains('|') || list_item(header).is_some() || header.starts_with(['>', '#']) {
        return None;
    }
    let columns = cells(header).len();
    if let Some((_, next)) = lines.get(at + 1)
        && let Some(align) = delimiter(next)
        && align.len() == columns
    {
        return Some((align, 2));
    }
    // The end of the text: the delimiter row is missing or half there.
    let partial = match lines.get(at + 1) {
        None => true,
        Some((_, next)) => {
            at + 2 == lines.len() && next.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
        }
    };
    (streaming && partial && header.starts_with('|')).then(|| {
        let taken = lines.len() - at;
        (vec![Align::Left; columns], taken)
    })
}

fn table_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains('|') && fence(line).is_none() && !trimmed.starts_with(['>', '#'])
}

/// A list marker at the start of a trimmed line: the marker and the text.
fn list_item(trimmed: &str) -> Option<(Marker, &str)> {
    for bullet in ["-", "*", "+"] {
        let Some(rest) = trimmed.strip_prefix(bullet) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(' ') else {
            continue;
        };
        let rest = rest.trim_start();
        for (mark, done) in [("[ ]", false), ("[x]", true), ("[X]", true)] {
            if let Some(task) = rest.strip_prefix(mark)
                && (task.is_empty() || task.starts_with(' '))
            {
                return Some((Marker::Task(done), task.trim_start()));
            }
        }
        return Some((Marker::Bullet, rest));
    }
    let digits = trimmed.len()
        - trimmed
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    let rest = trimmed[digits..]
        .strip_prefix(". ")
        .or_else(|| trimmed[digits..].strip_prefix(") "))?;
    (1..=9).contains(&digits).then(|| {
        (
            Marker::Number(trimmed[..digits].to_owned()),
            rest.trim_start(),
        )
    })
}

fn rule(trimmed: &str) -> bool {
    let mut marks = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first @ ('-' | '*' | '_')) = marks.next() else {
        return false;
    };
    let mut count = 1;
    marks.all(|c| {
        count += 1;
        c == first
    }) && count >= 3
}

/// The lines of a prose block, nesting list items by their indents.
fn prose(lines: &[(usize, &str)]) -> Vec<Line> {
    // The indents of the list items the current line is inside.
    let mut indents: Vec<usize> = Vec::new();
    lines
        .iter()
        .map(|(_, line)| {
            let trimmed = line.trim();
            let indent = line.len() - line.trim_start().len();
            if trimmed.is_empty() {
                return Line::Blank;
            }
            if rule(trimmed) {
                indents.clear();
                return Line::Rule;
            }
            if let Some((marker, text)) = list_item(trimmed) {
                while indents.last().is_some_and(|last| *last > indent) {
                    indents.pop();
                }
                if indents.last().is_none_or(|last| *last < indent) {
                    indents.push(indent);
                }
                return Line::Item(indents.len() - 1, marker, inline(text));
            }
            if indent > 0 && !indents.is_empty() {
                let depth = indents.iter().filter(|item| **item < indent).count();
                return Line::Continuation(depth.saturating_sub(1), inline(trimmed));
            }
            indents.clear();
            let hashes = trimmed.len() - trimmed.trim_start_matches('#').len();
            if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
                return Line::Heading(hashes, inline(trimmed[hashes..].trim()));
            }
            if let Some(rest) = trimmed.strip_prefix('>') {
                return Line::Quote(inline(rest.trim_start()));
            }
            Line::Text(inline(trimmed))
        })
        .collect()
}

/// Whether a blank line before `line` ends the prose block: not when a list
/// or its item goes on.
fn starts_paragraph(line: &str) -> bool {
    !line.starts_with([' ', '\t']) && list_item(line.trim()).is_none()
}

/// The blocks of a text, each with the byte it starts at.
fn parse_blocks(text: &str, streaming: bool) -> Vec<(usize, Block)> {
    let mut start = 0;
    let lines: Vec<(usize, &str)> = text
        .split_inclusive('\n')
        .map(|line| {
            let at = start;
            start += line.len();
            (at, line.trim_end_matches(['\n', '\r']))
        })
        .collect();
    let lines = lines.as_slice();
    let mut blocks = Vec::new();
    // The prose lines not yet put in a block: from, to.
    let mut pending: Option<(usize, usize)> = None;
    let flush = |pending: &mut Option<(usize, usize)>, blocks: &mut Vec<(usize, Block)>| {
        if let Some((from, to)) = pending.take() {
            blocks.push((lines[from].0, Block::Prose(prose(&lines[from..to]))));
        }
    };
    let mut blank = false;
    let mut at = 0;
    while at < lines.len() {
        let (byte, line) = lines[at];
        if let Some(open) = fence(line) {
            flush(&mut pending, &mut blocks);
            let mut code = String::new();
            at += 1;
            while at < lines.len() && !open.closes(lines[at].1) {
                let line = lines[at].1;
                let spaces = line.len() - line.trim_start_matches(' ').len();
                code.push_str(&line[spaces.min(open.indent)..]);
                code.push('\n');
                at += 1;
            }
            at += 1;
            code.truncate(code.trim_end_matches('\n').len());
            blocks.push((
                byte,
                Block::Code(Code {
                    lang: open.lang.to_owned(),
                    text: code,
                    spans: OnceCell::new(),
                }),
            ));
            blank = false;
            continue;
        }
        if let Some((align, head)) = table_head(lines, at, streaming) {
            flush(&mut pending, &mut blocks);
            blocks.push((byte, table(lines, &mut at, align, head)));
            blank = false;
            continue;
        }
        if line.trim().is_empty() {
            blank = pending.is_some();
        } else {
            if blank && starts_paragraph(line) {
                flush(&mut pending, &mut blocks);
            }
            blank = false;
            match &mut pending {
                Some((_, to)) => *to = at + 1,
                None => pending = Some((at, at + 1)),
            }
        }
        at += 1;
    }
    flush(&mut pending, &mut blocks);
    blocks
}

/// The table of `align`'s columns that starts at line `at`, which moves past
/// it. One too large to lay out is shown as written.
fn table(lines: &[(usize, &str)], at: &mut usize, align: Vec<Align>, head: usize) -> Block {
    let columns = align.len();
    let first = *at;
    let body = first + head;
    let mut end = body;
    while end < lines.len() && table_row(lines[end].1) {
        end += 1;
    }
    *at = end;
    if columns > MAX_COLUMNS || columns.saturating_mul(1 + end - body) > MAX_CELLS {
        let written: Vec<&str> = lines[first..end.min(lines.len())]
            .iter()
            .map(|(_, line)| *line)
            .collect();
        return Block::Code(Code {
            lang: String::new(),
            text: written.join("\n"),
            spans: OnceCell::new(),
        });
    }
    let row = |(_, line): &(usize, &str)| {
        cells(line)
            .iter()
            .take(columns)
            .map(|cell| inline(cell))
            .collect::<Vec<_>>()
    };
    let rows: Vec<Vec<Rich>> = std::iter::once(&lines[first])
        .chain(&lines[body.min(end)..end])
        .map(row)
        .collect();
    let widths = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| display_width(&cell.text))
                .max()
                .unwrap_or(0)
        })
        .collect();
    Block::Table(Table {
        align,
        rows,
        widths,
    })
}

/// Characters, with the wide ones of East Asian scripts and emoji as two.
fn display_width(text: &str) -> usize {
    text.chars().map(|c| 1 + usize::from(c >= '\u{2e80}')).sum()
}

/// What an entry draws of its blocks.
pub(crate) struct Shown<'a> {
    /// Each block with how many of its lines, or rows of a table, are drawn.
    pub(crate) blocks: Vec<(&'a Block, usize)>,
    /// The lines of the blocks left out altogether.
    pub(crate) left: usize,
}

/// The lines of a block, or the rows of a table.
fn length(block: &Block) -> usize {
    match block {
        Block::Prose(lines) => lines.len(),
        Block::Code(code) => code.text.lines().count(),
        Block::Table(table) => table.rows.len(),
    }
}

/// Shares the entry's lines and table cells among its blocks in order.
pub(crate) fn shown<'a>(blocks: impl IntoIterator<Item = &'a Block>, steps: usize) -> Shown<'a> {
    let (mut lines, mut cells) = (MAX_ENTRY_LINES * (1 + steps), MAX_ENTRY_CELLS * (1 + steps));
    let mut shown = Shown {
        blocks: Vec::new(),
        left: 0,
    };
    for block in blocks {
        if lines == 0 {
            shown.left += length(block);
            continue;
        }
        let drawn = match block {
            Block::Prose(_) => {
                let drawn = length(block).min(lines);
                lines -= drawn;
                // A block cut in the middle counts what it leaves out.
                shown.left += length(block) - drawn;
                drawn
            }
            Block::Code(_) => {
                let drawn = length(block).min(super::MAX_LINES).min(lines);
                // An empty block takes room too.
                lines -= drawn.max(1);
                drawn
            }
            Block::Table(table) => {
                // Every column counts, written or not.
                let columns = table.align.len().max(1);
                let drawn = table.rows.len().min(MAX_ROWS).min(cells / columns);
                cells -= drawn * columns;
                lines -= 1;
                drawn
            }
        };
        shown.blocks.push((block, drawn));
    }
    shown
}

/// The texts of a document as drawn, in drawing order, for find.
pub(crate) fn texts(document: &Document) -> Vec<String> {
    let mut texts = Vec::new();
    for (block, drawn) in shown(document.blocks().map(|block| &**block), 0).blocks {
        match block {
            Block::Prose(lines) => {
                texts.extend(lines.iter().take(drawn).filter_map(|line| match line {
                    Line::Heading(_, rich)
                    | Line::Item(_, _, rich)
                    | Line::Continuation(_, rich)
                    | Line::Quote(rich)
                    | Line::Text(rich) => Some(rich.text.clone()),
                    Line::Rule | Line::Blank => None,
                }));
            }
            Block::Code(code) if drawn > 0 => {
                texts.push(super::first_lines(&code.text, drawn).0.to_owned());
            }
            Block::Code(_) => {}
            Block::Table(table) => texts.extend(
                table
                    .rows
                    .iter()
                    .take(drawn)
                    .flatten()
                    .map(|cell| cell.text.clone()),
            ),
        }
    }
    texts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(text: &str) -> Vec<Block> {
        Document::parse(text)
            .blocks()
            .map(|block| (**block).clone())
            .collect()
    }

    /// A line as its kind, depth and text.
    fn line(line: &Line) -> String {
        match line {
            Line::Heading(level, rich) => format!("h{level} {}", rich.text),
            Line::Item(depth, marker, rich) => format!("item{depth} {marker:?} {}", rich.text),
            Line::Continuation(depth, rich) => format!("more{depth} {}", rich.text),
            Line::Quote(rich) => format!("quote {}", rich.text),
            Line::Rule => "rule".into(),
            Line::Blank => "blank".into(),
            Line::Text(rich) => format!("text {}", rich.text),
        }
    }

    fn table(block: &Block) -> Vec<Vec<&str>> {
        match block {
            Block::Table(table) => table
                .rows
                .iter()
                .map(|row| row.iter().map(|cell| cell.text.as_str()).collect())
                .collect(),
            other => panic!("not a table: {other:?}"),
        }
    }

    #[test]
    fn lists_nest_by_indent_and_tasks_are_told_apart() {
        let parsed = blocks(
            "## Plan\n\n- first\n   - nested\n     still nested\n       1. deeper\n- [x] done\n- [ ] not\n\n- loose\n\nplain\n> quote\n- - -\n#hashtag",
        );
        let lines: Vec<Vec<String>> = parsed
            .iter()
            .map(|block| match block {
                Block::Prose(lines) => lines.iter().map(line).collect(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            lines.concat(),
            [
                "h2 Plan",
                "blank",
                "item0 Bullet first",
                "item1 Bullet nested",
                "more1 still nested",
                "item2 Number(\"1\") deeper",
                "item0 Task(true) done",
                "item0 Task(false) not",
                "blank",
                "item0 Bullet loose",
                "text plain",
                "quote quote",
                "rule",
                "text #hashtag",
            ]
        );
    }

    #[test]
    fn fences_hide_markdown_and_keep_their_language() {
        let parsed = blocks("a ``` not a fence\n  ```rust\n  | x |\n    y\n  ```\n~~~~\n```\n~~~~");
        assert!(matches!(&parsed[0], Block::Prose(_)));
        let codes: Vec<(&str, &str)> = parsed[1..]
            .iter()
            .map(|block| match block {
                Block::Code(code) => (code.lang.as_str(), code.text.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(codes, [("rust", "| x |\n  y"), ("", "```")]);
    }

    #[test]
    fn a_table_is_one_from_its_first_pipe_while_it_streams() {
        let text = "| Name | Size |\n|:-----|-----:|\n| `a|b` | 1 \\| 2 |\n| short |\n";
        for end in 1..=text.len() {
            let mut growing = Document::default();
            growing.update(&text[..end], true);
            let parsed: Vec<Block> = growing.blocks().map(|block| (**block).clone()).collect();
            assert!(
                matches!(parsed.as_slice(), [Block::Table(_)]),
                "after {:?}: {parsed:?}",
                &text[..end]
            );
        }
        let parsed = blocks(text);
        assert_eq!(
            table(&parsed[0]),
            [vec!["Name", "Size"], vec!["a|b", "1 | 2"], vec!["short"]]
        );
        let Block::Table(found) = &parsed[0] else {
            unreachable!()
        };
        assert_eq!(found.align, [Align::Left, Align::Right]);
        assert_eq!(table(&blocks("a | b\n--|--\nc | d\n\nx | y")[0]).len(), 2);
        assert!(matches!(blocks("a | b\n\nc")[0], Block::Prose(_)));
    }

    #[test]
    fn a_growing_text_reads_like_a_whole_one_and_keeps_finished_blocks() {
        let text = "# T\n\nfirst **bold** para\n\n- item\n\n- [ ] task\n\n```ts\nconst x = 1;\n```\n\nafter\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nx | y\n--|--\nz\n\n~~~\ncode\n~~~\n-\n\n- last";
        let mut grown = Document::default();
        for (at, c) in text.char_indices() {
            grown.update(&text[..at + c.len_utf8()], true);
            let mut whole = Document::default();
            whole.update(&text[..at + c.len_utf8()], true);
            assert_eq!(grown.blocks, whole.blocks, "at byte {at}");
        }
        let code = Rc::clone(
            grown
                .blocks()
                .find(|block| matches!(***block, Block::Code(_)))
                .expect("code"),
        );
        grown.update(&format!("{text}\n\nmore"), false);
        assert!(grown.blocks().any(|block| Rc::ptr_eq(block, &code)));
    }

    #[test]
    fn a_line_of_pipes_is_a_table_only_while_it_streams() {
        let text = "Note:\n\n|x| is the absolute value";
        let mut document = Document::default();
        document.update(text, true);
        assert!(document.blocks().any(|b| matches!(**b, Block::Table(_))));
        document.update(text, false);
        assert_eq!(document.blocks, Document::parse(text).blocks);
        assert!(document.blocks().all(|b| matches!(**b, Block::Prose(_))));
    }

    #[test]
    fn a_huge_table_shows_as_written_and_short_rows_are_not_padded() {
        let table = |columns: usize, rows: usize| {
            format!(
                "{}\n{}\n{}",
                "|a".repeat(columns),
                "|-".repeat(columns),
                "|\n".repeat(rows)
            )
        };
        for (columns, rows) in [(3000, 3000), (65, 1), (64, 200)] {
            let text = table(columns, rows);
            match blocks(&text).as_slice() {
                [Block::Code(code)] => assert_eq!(code.text, text.trim_end()),
                other => panic!("{columns}x{rows}: {} blocks", other.len()),
            }
        }
        match blocks(&table(64, 100)).as_slice() {
            [Block::Table(found)] => {
                assert_eq!(found.rows.len(), 101);
                assert!(found.rows[1..].iter().all(|row| row.len() <= 1));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_entry_draws_a_bounded_number_of_lines_and_cells() {
        let wide = format!(
            "{}\n{}\n{}",
            "|a".repeat(64),
            "|-".repeat(64),
            "|\n".repeat(99)
        );
        let text = format!(
            "{}{}{}",
            format!("{wide}\n").repeat(39),
            "```\nx\n```\n".repeat(3000),
            "- x\n".repeat(3000)
        );
        let document = Document::parse(&text);
        let entry = shown(document.blocks().map(|block| &**block), 0);
        let cells: usize = entry
            .blocks
            .iter()
            .filter_map(|(block, rows)| match block {
                Block::Table(table) => Some(rows * table.align.len()),
                _ => None,
            })
            .sum();
        assert!(cells <= MAX_ENTRY_CELLS && cells > MAX_ENTRY_CELLS - 64);
        assert!(entry.blocks.len() <= MAX_ENTRY_LINES);
        assert!(entry.left > 0);
        let found = texts(&document).len();
        assert!(found <= MAX_ENTRY_LINES + MAX_ENTRY_CELLS, "{found}");
    }

    #[test]
    fn each_step_draws_one_more_budget_of_lines_and_cells() {
        let text = "- x\n".repeat(MAX_ENTRY_LINES * 2 + 50);
        let document = Document::parse(&text);
        let drawn = |steps| {
            let entry = shown(document.blocks().map(|block| &**block), steps);
            let lines: usize = entry.blocks.iter().map(|(_, drawn)| drawn).sum();
            (lines, entry.left)
        };
        let (first, left_first) = drawn(0);
        let (second, left_second) = drawn(1);
        let (third, left_third) = drawn(2);
        assert_eq!(first, MAX_ENTRY_LINES);
        assert_eq!(second, MAX_ENTRY_LINES * 2);
        assert_eq!(third, MAX_ENTRY_LINES * 2 + 50);
        assert_eq!(
            (left_first, left_second, left_third),
            (MAX_ENTRY_LINES + 50, 50, 0),
            "a list cut in the middle says how much it leaves out"
        );
    }
}
