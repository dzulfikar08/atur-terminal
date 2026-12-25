//! The unified diffs of a thread's turns as files and hunks, for the diff
//! panel: parsing, the side-by-side pairing of a hunk's lines, combining the
//! turns' files, and telling test files.

use std::cell::OnceCell;

use super::highlight::{Lang, Spans, State, tokenize_line};
use super::transcript::DiffLine;

/// One line of a hunk. `kind` is `Added`, `Removed` or `Context`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) kind: DiffLine,
    /// The text without the `+`, `-` or space the diff put before it.
    pub(crate) text: String,
    /// Its line number in the old file, for a removed or context line.
    pub(crate) old: Option<u32>,
    /// Its line number in the new file, for an added or context line.
    pub(crate) new: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    /// The `@@ … @@` line as written.
    pub(crate) header: String,
    pub(crate) lines: Vec<Line>,
    /// The colours of each line's code, read when first drawn.
    colors: OnceCell<Vec<Spans>>,
}

impl Hunk {
    /// The code colours of `line`, one of this hunk's. The old and the new
    /// file are read apart, so a removed line's open comment or string does
    /// not run into the added ones.
    pub(crate) fn colors(&self, lang: Lang, line: &Line) -> Option<&Spans> {
        let colors = self.colors.get_or_init(|| {
            let (mut old, mut new) = (State::default(), State::default());
            self.lines
                .iter()
                .map(|line| match line.kind {
                    DiffLine::Removed => tokenize_line(lang, &line.text, &mut old),
                    DiffLine::Added => tokenize_line(lang, &line.text, &mut new),
                    _ => {
                        tokenize_line(lang, &line.text, &mut old);
                        tokenize_line(lang, &line.text, &mut new)
                    }
                })
                .collect()
        });
        let offset = std::ptr::from_ref(line).addr() - self.lines.as_ptr().addr();
        colors.get(offset / size_of::<Line>())
    }
}

/// What a turn did to one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FileDiff {
    /// The file's path after the change; before it, for a deleted file.
    pub(crate) path: String,
    pub(crate) hunks: Vec<Hunk>,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    /// The diff only says the binary file differs.
    pub(crate) binary: bool,
    /// How many rows the file draws, stacked and split, read once.
    rows: OnceCell<[usize; 2]>,
}

impl FileDiff {
    /// The line of the new file the first change is at, for opening it in
    /// an editor there; a removal counts at the line that follows it.
    pub(crate) fn first_change(&self) -> Option<u32> {
        let mut next = None;
        for hunk in &self.hunks {
            for line in &hunk.lines {
                match line.kind {
                    DiffLine::Added => return line.new,
                    DiffLine::Removed => return Some(next.or(line.old).unwrap_or(1).max(1)),
                    _ => next = line.new.map(|new| new.saturating_add(1)),
                }
            }
        }
        None
    }

    /// How many rows the file draws: a row for each hunk header and for
    /// the binary notice, and one for each stacked line or split row.
    pub(crate) fn rows(&self, split: bool) -> usize {
        self.rows.get_or_init(|| {
            let mut counts = [usize::from(self.binary); 2];
            for hunk in &self.hunks {
                counts[0] += 1 + hunk.lines.len();
                counts[1] += 1 + split_row_count(&hunk.lines);
            }
            counts
        })[usize::from(split)]
    }
}

/// The turn's changes, as the agent's latest diff of it.
#[derive(Debug)]
pub(crate) struct TurnChanges {
    /// The number of the record that began the diff, which names the turn
    /// across rebuilds of the transcript.
    pub(crate) seq: u64,
    /// Which turn of the loaded history it is, from 1.
    pub(crate) number: usize,
    /// The first words of the prompt that started it.
    pub(crate) hint: String,
    /// The transcript entry that shows the diff folded.
    pub(crate) entry: usize,
    pub(crate) diff: String,
    files: OnceCell<Vec<FileDiff>>,
}

impl TurnChanges {
    pub(crate) fn new(seq: u64, number: usize, hint: String, entry: usize, diff: String) -> Self {
        Self {
            seq,
            number,
            hint,
            entry,
            diff,
            files: OnceCell::new(),
        }
    }

    /// Replaces the diff with a later one of the same turn.
    pub(crate) fn update(&mut self, diff: String) {
        self.diff = diff;
        self.files = OnceCell::new();
    }

    /// The diff's files, read once.
    pub(crate) fn files(&self) -> &[FileDiff] {
        self.files
            .get_or_init(|| merge_same_path(parse(&self.diff)))
    }
}

/// One file once: the sections of a diff that name the same path, such as
/// a turn's several edits of one file, join as hunks in order.
fn merge_same_path(files: Vec<FileDiff>) -> Vec<FileDiff> {
    let mut merged: Vec<FileDiff> = Vec::with_capacity(files.len());
    for file in files {
        // A section that names no file has nothing to show or open.
        if file.path.trim().is_empty() {
            continue;
        }
        match merged.iter_mut().find(|known| known.path == file.path) {
            Some(known) => {
                known.hunks.extend(file.hunks);
                known.added += file.added;
                known.removed += file.removed;
                known.binary |= file.binary;
            }
            None => merged.push(file),
        }
    }
    merged
}

/// The first words of a prompt, for naming the turn it started.
pub(crate) fn hint(prompt: &str) -> String {
    const WORDS: usize = 6;
    const CHARS: usize = 48;
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('>'))
        .unwrap_or_default();
    let words: Vec<&str> = line.split_whitespace().collect();
    let mut text = words[..words.len().min(WORDS)].join(" ");
    let mut cut = words.len() > WORDS;
    if text.chars().count() > CHARS {
        text = text.chars().take(CHARS).collect::<String>();
        cut = true;
    }
    if cut {
        text.push('…');
    }
    text
}

/// The largest start or count of a hunk header read as such.
const MAX_HUNK_NUMBER: u32 = u32::MAX - 1_000_000;

/// A diff's `@@ -a,b +c,d @@` as the first line of each side and how many
/// lines it has there; a missing count is one.
fn hunk_range(header: &str) -> Option<(u32, u32, u32, u32)> {
    let inner = header.strip_prefix("@@ -")?;
    let (old, rest) = inner.split_once(" +")?;
    let new = rest.split_once(" @@").map_or(rest, |(new, _)| new);
    // Numbers near u32::MAX would overflow the line counting.
    let number = |text: &str| text.parse::<u32>().ok().filter(|&n| n <= MAX_HUNK_NUMBER);
    let side = |text: &str| -> Option<(u32, u32)> {
        match text.split_once(',') {
            Some((start, count)) => Some((number(start)?, number(count)?)),
            None => Some((number(text)?, 1)),
        }
    };
    let (old_start, old_count) = side(old)?;
    let (new_start, new_count) = side(new)?;
    Some((old_start, old_count, new_start, new_count))
}

/// The path a `---` or `+++` line names, without git's `a/` or `b/`;
/// `None` for no file (`/dev/null`).
fn header_path(text: &str) -> Option<String> {
    // A timestamp follows the path after a tab.
    let path = text.split('\t').next().unwrap_or(text).trim();
    if path == "/dev/null" {
        return None;
    }
    let path = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path);
    Some(path.to_owned())
}

/// The new path of a `diff --git a/x b/x` line.
fn git_path(rest: &str) -> String {
    let rest = rest.trim();
    match rest.rsplit_once(" b/") {
        Some((_, new)) => new.to_owned(),
        None => rest.to_owned(),
    }
}

/// The lines of one hunk, read by the counts in its header so a removed
/// line that reads like a file header stays a line. Returns the lines after
/// the hunk.
fn read_hunk<'a>(
    header: &str,
    mut rest: std::slice::Iter<'a, &'a str>,
    file: &mut FileDiff,
) -> (Hunk, std::slice::Iter<'a, &'a str>) {
    let (old_start, mut old_left, new_start, mut new_left) =
        hunk_range(header).unwrap_or((1, 0, 1, 0));
    let (mut old, mut new) = (old_start, new_start);
    let mut lines = Vec::new();
    while old_left > 0 || new_left > 0 {
        let Some(&line) = rest.as_slice().first() else {
            break;
        };
        // A diff cut short continues with the next file.
        if line.starts_with("diff --git ") {
            break;
        }
        let (kind, text) = match line.chars().next() {
            Some('+') => (DiffLine::Added, &line[1..]),
            Some('-') => (DiffLine::Removed, &line[1..]),
            Some(' ') => (DiffLine::Context, &line[1..]),
            None => (DiffLine::Context, ""),
            // "\ No newline at end of file".
            Some('\\') => {
                rest.next();
                continue;
            }
            Some(_) => break,
        };
        rest.next();
        let mut entry = Line {
            kind,
            text: text.to_owned(),
            old: None,
            new: None,
        };
        if kind != DiffLine::Added {
            entry.old = Some(old);
            old = old.saturating_add(1);
            old_left = old_left.saturating_sub(1);
            file.removed += usize::from(kind == DiffLine::Removed);
        }
        if kind != DiffLine::Removed {
            entry.new = Some(new);
            new = new.saturating_add(1);
            new_left = new_left.saturating_sub(1);
            file.added += usize::from(kind == DiffLine::Added);
        }
        lines.push(entry);
    }
    (
        Hunk {
            header: header.to_owned(),
            lines,
            colors: OnceCell::new(),
        },
        rest,
    )
}

/// Reads a unified diff, git's or plain, into its files. Text that is no
/// diff gives none.
pub(crate) fn parse(diff: &str) -> Vec<FileDiff> {
    let all: Vec<&str> = diff.lines().collect();
    let mut rest = all.iter();
    let mut files: Vec<FileDiff> = Vec::new();
    // A `---` line opens a file only when no `diff --git` line did.
    let mut headed = false;
    while let Some(&line) = rest.next() {
        if let Some(path) = line.strip_prefix("diff --git ") {
            files.push(FileDiff {
                path: git_path(path),
                ..FileDiff::default()
            });
            headed = true;
        } else if let Some(old) = line.strip_prefix("--- ") {
            if !headed {
                files.push(FileDiff::default());
            }
            headed = false;
            if let Some(file) = files.last_mut() {
                // The file the change leaves behind names it; a deleted one
                // keeps its old name.
                if let Some(path) = header_path(old) {
                    file.path = path;
                }
            }
        } else if let Some(new) = line.strip_prefix("+++ ") {
            if let (Some(file), Some(path)) = (files.last_mut(), header_path(new)) {
                file.path = path;
            }
        } else if line.starts_with("@@")
            && let Some(file) = files.last_mut()
        {
            let (hunk, after) = read_hunk(line, rest.clone(), file);
            rest = after;
            file.hunks.push(hunk);
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            if let Some(file) = files.last_mut() {
                file.binary = true;
            }
        } else if let Some(path) = line.strip_prefix("rename to ")
            && let Some(file) = files.last_mut()
        {
            path.trim().clone_into(&mut file.path);
        }
    }
    files
}

/// One row of a side-by-side hunk: what the old file has, and what the new
/// has, at the same height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SplitRow<'a> {
    pub(crate) left: Option<&'a Line>,
    pub(crate) right: Option<&'a Line>,
}

/// Pairs a hunk's lines for two columns: context on both sides, and each run
/// of removed lines next to the run of added lines that follows it.
pub(crate) fn split_rows(lines: &[Line]) -> Vec<SplitRow<'_>> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut at = 0;
    while at < lines.len() {
        let line = &lines[at];
        if line.kind == DiffLine::Context {
            rows.push(SplitRow {
                left: Some(line),
                right: Some(line),
            });
            at += 1;
            continue;
        }
        let removed_end = at
            + lines[at..]
                .iter()
                .take_while(|line| line.kind == DiffLine::Removed)
                .count();
        let added_end = removed_end
            + lines[removed_end..]
                .iter()
                .take_while(|line| line.kind == DiffLine::Added)
                .count();
        let (removed, added) = (&lines[at..removed_end], &lines[removed_end..added_end]);
        for row in 0..removed.len().max(added.len()) {
            rows.push(SplitRow {
                left: removed.get(row),
                right: added.get(row),
            });
        }
        at = added_end;
    }
    rows
}

/// How many rows `split_rows` gives for `lines`, without building them.
pub(crate) fn split_row_count(lines: &[Line]) -> usize {
    let mut rows = 0;
    let (mut removed, mut added) = (0usize, 0usize);
    for line in lines {
        match line.kind {
            // Added lines pair with the removed run before them.
            DiffLine::Removed if added > 0 => {
                rows += removed.max(added);
                (removed, added) = (1, 0);
            }
            DiffLine::Removed => removed += 1,
            DiffLine::Added => added += 1,
            _ => {
                rows += removed.max(added) + 1;
                (removed, added) = (0, 0);
            }
        }
    }
    rows + removed.max(added)
}

/// One file across several turns. Each turn's diff counts from where the
/// turn began, so the hunks of two turns can't be merged into one diff;
/// they stay apart, in turn order.
#[derive(Debug)]
pub(crate) struct Combined<'a> {
    pub(crate) path: &'a str,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    /// The turns that changed it, by number, with what each did.
    pub(crate) parts: Vec<(usize, &'a FileDiff)>,
}

/// The files of `turns`, oldest turn first, each once with its parts.
pub(crate) fn combine<'a>(turns: &[&'a TurnChanges]) -> Vec<Combined<'a>> {
    let mut files: Vec<Combined<'a>> = Vec::new();
    for turn in turns {
        for file in turn.files() {
            let at = files
                .iter()
                .position(|combined| combined.path == file.path)
                .unwrap_or_else(|| {
                    files.push(Combined {
                        path: &file.path,
                        added: 0,
                        removed: 0,
                        parts: Vec::new(),
                    });
                    files.len() - 1
                });
            let combined = &mut files[at];
            combined.added += file.added;
            combined.removed += file.removed;
            combined.parts.push((turn.number, file));
        }
    }
    files
}

/// Whether a path is a test file: in a `test`, `tests`, `__tests__` or
/// `spec` folder, or named `*_test.*`, `*.test.*`, `*.spec.*` or `test_*.py`.
pub(crate) fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts: Vec<&str> = lower.split('/').collect();
    let Some(name) = parts.pop() else {
        return false;
    };
    if parts
        .iter()
        .any(|folder| matches!(*folder, "test" | "tests" | "__tests__" | "spec"))
    {
        return true;
    }
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    name.contains(".test.")
        || name.contains(".spec.")
        || (stem.ends_with("_test") && name.contains('.'))
        || (stem.starts_with("test_") && extension == Some("py"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIT: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 111..222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,4 @@
 one
-two
+TWO
+two and a half
 three
diff --git a/tests/b_test.py b/tests/b_test.py
new file mode 100644
--- /dev/null
+++ b/tests/b_test.py
@@ -0,0 +1,2 @@
+x
+y
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-gone
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
";

    #[test]
    fn a_git_diff_reads_into_files_with_counts_and_line_numbers() {
        let files = parse(GIT);
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["src/a.rs", "tests/b_test.py", "old.txt", "img.png"]);
        assert_eq!((files[0].added, files[0].removed), (2, 1));
        assert_eq!((files[1].added, files[1].removed), (2, 0));
        assert_eq!((files[2].added, files[2].removed), (0, 1));
        assert!(files[3].binary && files[3].hunks.is_empty());
        let lines = &files[0].hunks[0].lines;
        assert_eq!(lines.len(), 5);
        assert_eq!((lines[1].old, lines[1].new), (Some(2), None));
        assert_eq!((lines[2].old, lines[2].new), (None, Some(2)));
        assert_eq!((lines[4].old, lines[4].new), (Some(3), Some(4)));
        assert_eq!(lines[1].text, "two");
        assert_eq!(files[0].first_change(), Some(2));
        // A deleted file's removal counts at line 1.
        assert_eq!(files[2].first_change(), Some(1));
    }

    /// A removed line whose text starts with `-- ` reads like a `---` header.
    #[test]
    fn a_removed_line_that_reads_like_a_header_stays_a_line() {
        let diff = "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,1 @@\n--- comment\n keep\n";
        let files = parse(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "q.sql");
        assert_eq!((files[0].added, files[0].removed), (0, 1));
        assert_eq!(files[0].hunks[0].lines[0].text, "-- comment");
    }

    #[test]
    fn a_diff_cut_short_and_plain_text_do_not_panic() {
        // The hunk promises more lines than there are, then a file follows.
        let files = parse(
            "diff --git a/a b/a\n@@ -1,9 +1,9 @@\n x\ndiff --git a/b b/b\n@@ -1 +1 @@\n-a\n+b",
        );
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].hunks[0].lines.len(), 1);
        assert_eq!((files[1].added, files[1].removed), (1, 1));
        assert!(parse("just some words").is_empty());
        assert!(parse("").is_empty());
    }

    #[test]
    fn a_rename_keeps_the_new_path() {
        let files = parse("diff --git a/x b/y\nrename from x\nrename to y\n");
        assert_eq!(files[0].path, "y");
    }

    #[test]
    fn split_rows_pair_a_removed_run_with_the_added_run_after_it() {
        let diff = "--- a/f\n+++ b/f\n@@ -1,4 +1,4 @@\n a\n-b\n-c\n+B\n d\n+e\n";
        let files = parse(diff);
        let rows = split_rows(&files[0].hunks[0].lines);
        let texts: Vec<(Option<&str>, Option<&str>)> = rows
            .iter()
            .map(|row| {
                (
                    row.left.map(|line| line.text.as_str()),
                    row.right.map(|line| line.text.as_str()),
                )
            })
            .collect();
        assert_eq!(
            texts,
            [
                (Some("a"), Some("a")),
                (Some("b"), Some("B")),
                (Some("c"), None),
                (Some("d"), Some("d")),
                (None, Some("e")),
            ]
        );
    }

    fn turn(number: usize, diff: &str) -> TurnChanges {
        TurnChanges::new(
            u64::try_from(number).unwrap_or(0),
            number,
            String::new(),
            0,
            diff.to_owned(),
        )
    }

    /// Turn diffs each count from the start of their turn, so a file two
    /// turns touched keeps one part per turn rather than one merged hunk.
    #[test]
    fn combining_turns_lists_each_file_once_with_a_part_per_turn() {
        let first = turn(
            1,
            "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n--- a/y\n+++ b/y\n@@ -0,0 +1 @@\n+n\n",
        );
        let second = turn(3, "--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n b\n+c\n");
        let combined = combine(&[&first, &second]);
        assert_eq!(combined.len(), 2);
        assert_eq!(combined[0].path, "x");
        assert_eq!((combined[0].added, combined[0].removed), (2, 1));
        let numbers: Vec<usize> = combined[0]
            .parts
            .iter()
            .map(|(number, _)| *number)
            .collect();
        assert_eq!(numbers, [1, 3]);
        assert_eq!(combined[1].path, "y");
    }

    #[test]
    fn updating_a_turn_reads_its_new_diff() {
        let mut changes = turn(1, "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(changes.files().len(), 1);
        changes.update(
            "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n--- a/z\n+++ b/z\n@@ -1 +1 @@\n-a\n+b\n".into(),
        );
        assert_eq!(changes.files().len(), 2);
    }

    #[test]
    fn test_files_are_told_by_folder_and_name() {
        for path in [
            "tests/a.rs",
            "src/__tests__/a.ts",
            "pkg/test/a.go",
            "spec/models/user.rb",
            "src/a_test.go",
            "src/a.test.ts",
            "src/a.spec.tsx",
            "pkg/test_a.py",
            "SRC/Tests/A.rs",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "src/a.rs",
            "src/contest/a.rs",
            "src/latest.ts",
            "src/test_a.rs",
            "docs/testing.md",
            "src/protest.js",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn a_hint_is_the_first_words_of_the_first_plain_line() {
        assert_eq!(hint("fix the bug"), "fix the bug");
        assert_eq!(hint("> quoted\n\nfix it now"), "fix it now");
        assert_eq!(
            hint("one two three four five six seven eight"),
            "one two three four five six…"
        );
        assert_eq!(hint(""), "");
    }

    #[test]
    fn split_row_count_matches_split_rows() {
        for diff in [
            "--- a/f\n+++ b/f\n@@ -1,4 +1,4 @@\n a\n-b\n-c\n+B\n d\n+e\n",
            "--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n-c\n+d\n-e\n+f\n",
            "--- a/f\n+++ b/f\n@@ -1,2 +1,0 @@\n-a\n-b\n",
            "--- a/f\n+++ b/f\n@@ -0,0 +1,2 @@\n+a\n+b\n",
            "--- a/f\n+++ b/f\n@@ -1,5 +1,5 @@\n-a\n+b\n x\n+c\n-d\n+e\n",
        ] {
            let files = parse(diff);
            let lines = &files[0].hunks[0].lines;
            assert_eq!(split_row_count(lines), split_rows(lines).len(), "{diff}");
        }
        assert_eq!(split_row_count(&[]), 0);
        let files = parse("--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-a\n+b\n x\n");
        assert_eq!((files[0].rows(false), files[0].rows(true)), (4, 3));
    }

    #[test]
    fn hunk_numbers_near_the_limit_do_not_overflow() {
        let max = u32::MAX;
        for header in [
            format!("@@ -{max},2 +{max},2 @@"),
            "@@ -4294967294,2 +4294967294,2 @@".to_string(),
            format!("@@ -1,{max} +1,{max} @@"),
        ] {
            let diff = format!("--- a/f\n+++ b/f\n{header}\n a\n-b\n+c\n d\n");
            let files = parse(&diff);
            assert_eq!(files.len(), 1);
            // The header is no hunk range, so the hunk has no lines.
            assert!(files[0].hunks[0].lines.is_empty(), "{header}");
            assert_eq!(files[0].first_change(), None);
        }
        // Just under the limit still counts, and saturates when it must.
        let start = MAX_HUNK_NUMBER;
        let diff = format!("--- a/f\n+++ b/f\n@@ -{start},1 +{start},1 @@\n a\n");
        let files = parse(&diff);
        assert_eq!(files[0].hunks[0].lines[0].new, Some(start));
        let lines = vec![
            Line {
                kind: DiffLine::Context,
                text: String::new(),
                old: Some(u32::MAX),
                new: Some(u32::MAX),
            },
            Line {
                kind: DiffLine::Removed,
                text: String::new(),
                old: Some(u32::MAX),
                new: None,
            },
        ];
        let file = FileDiff {
            hunks: vec![Hunk {
                header: String::new(),
                lines,
                colors: OnceCell::new(),
            }],
            ..FileDiff::default()
        };
        assert_eq!(file.first_change(), Some(u32::MAX));
    }

    #[test]
    fn sections_without_a_path_are_dropped() {
        let changes = turn(
            1,
            "--- \n+++ \n@@ -1 +1 @@\n-a\n+b\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n",
        );
        let paths: Vec<&str> = changes.files().iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["x"]);
    }
}
