//! Unified diffs of a file change, built from what an agent reports about
//! it, for agents that send no diff text of their own.

use std::fmt::Write as _;

use serde_json::Value;

use crate::json::{at, str_at};

/// The most lines, and bytes, of a diff; more is cut. The bytes stay within
/// what the protocol keeps of one event's text.
const MAX_LINES: usize = 2000;
const MAX_BYTES: usize = 200 * 1024;
/// The largest hunk start `patched` passes on.
const MAX_START: u64 = 2_147_483_647;

/// A diff under construction that stops at the limits.
struct Out {
    text: String,
    lines: usize,
    cut: bool,
}

impl Out {
    fn new(old: &str, new: &str) -> Self {
        Self {
            text: format!("--- {old}\n+++ {new}\n"),
            lines: 0,
            cut: false,
        }
    }

    fn header(&mut self, line: &str) {
        if !self.cut {
            self.text.push_str(line);
            self.text.push('\n');
        }
    }

    /// Adds one hunk line; false once the limits are reached.
    fn line(&mut self, line: &str) -> bool {
        if self.cut || self.lines >= MAX_LINES || self.text.len() + line.len() + 1 > MAX_BYTES {
            self.cut = true;
            return false;
        }
        self.text.push_str(line);
        self.text.push('\n');
        self.lines += 1;
        true
    }

    fn finish(mut self) -> String {
        if self.cut {
            self.text.push_str("\\ (cut)\n");
        }
        self.text
    }
}

/// The diff of a file Claude Code created: every line added.
pub(crate) fn created(path: &str, content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut out = Out::new("/dev/null", &format!("b/{path}"));
    out.header(&format!("@@ -0,0 +1,{} @@", lines.len()));
    for line in &lines {
        if !out.line(&format!("+{line}")) {
            break;
        }
    }
    out.finish()
}

/// The diff of an update from Claude Code's `structuredPatch`: hunks of
/// `{oldStart, oldLines, newStart, newLines, lines}`. `None` without hunks.
pub(crate) fn patched(path: &str, structured: &Value) -> Option<String> {
    let list = structured.as_array().filter(|items| !items.is_empty())?;
    let mut out = Out::new(&format!("a/{path}"), &format!("b/{path}"));
    let mut any = false;
    for hunk in list {
        let number = |key: &str| at(hunk, &[key]).and_then(Value::as_u64);
        let (from, from_len) = (number("oldStart")?, number("oldLines")?);
        let (to, to_len) = (number("newStart")?, number("newLines")?);
        // Starts no file has: the panel counts lines in u32.
        if from > MAX_START || to > MAX_START {
            continue;
        }
        any = true;
        out.header(&format!("@@ -{from},{from_len} +{to},{to_len} @@"));
        for line in hunk.get("lines")?.as_array()? {
            if !out.line(line.as_str()?) {
                break;
            }
        }
    }
    any.then(|| out.finish())
}

/// Whether ACP's change creates the file: no `oldText`, or an empty one.
pub(crate) fn is_creation(change: &Value) -> bool {
    str_at(change, &["oldText"]).is_none_or(str::is_empty)
}

/// A whole-file replacement, for texts that differ only in their final
/// newline or line endings: every old line out, every new line in, each
/// side's missing final newline marked.
fn rewritten(path: &str, old: &str, new: &str) -> String {
    let (old_lines, new_lines): (Vec<&str>, Vec<&str>) =
        (old.lines().collect(), new.lines().collect());
    let mut out = Out::new(&format!("a/{path}"), &format!("b/{path}"));
    out.header(&format!(
        "@@ -1,{} +1,{} @@",
        old_lines.len(),
        new_lines.len()
    ));
    let sides = [("-", &old_lines, old), ("+", &new_lines, new)];
    'sides: for (sign, lines, text) in sides {
        for line in lines {
            if !out.line(&format!("{sign}{line}")) {
                break 'sides;
            }
        }
        if !text.ends_with('\n') && !out.line("\\ No newline at end of file") {
            break;
        }
    }
    out.finish()
}

/// The diff of a changed file from ACP's `{path, oldText, newText}`: the
/// lines both texts share at the start and end stay as context, the middle
/// is removed and added. `None` without a `newText`.
pub(crate) fn replaced(path: &str, change: &Value) -> Option<String> {
    let new = str_at(change, &["newText"])?;
    if is_creation(change) {
        return Some(created(path, new));
    }
    let old = str_at(change, &["oldText"])?;
    let (old_text, new_text) = (old, new);
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let shared = |a: &[&str], b: &[&str]| a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let start = shared(&old, &new);
    let end = shared(
        &old.iter().rev().copied().collect::<Vec<_>>()[..old.len() - start],
        &new.iter().rev().copied().collect::<Vec<_>>()[..new.len() - start],
    );
    let (old_mid, new_mid) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    if old_mid.is_empty() && new_mid.is_empty() {
        return (old_text != new_text).then(|| rewritten(path, old_text, new_text));
    }
    let before = start.min(3);
    let after = end.min(3);
    let first = start - before;
    let mut out = Out::new(&format!("a/{path}"), &format!("b/{path}"));
    let mut header = String::new();
    let _ = write!(
        header,
        "@@ -{},{} +{},{} @@",
        first + 1,
        before + old_mid.len() + after,
        first + 1,
        before + new_mid.len() + after,
    );
    out.header(&header);
    let rows = old[first..start]
        .iter()
        .map(|line| format!(" {line}"))
        .chain(old_mid.iter().map(|line| format!("-{line}")))
        .chain(new_mid.iter().map(|line| format!("+{line}")))
        .chain(
            old[old.len() - end..old.len() - end + after]
                .iter()
                .map(|line| format!(" {line}")),
        );
    for row in rows {
        if !out.line(&row) {
            break;
        }
    }
    Some(out.finish())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_created_file_is_all_added_lines() {
        assert_eq!(
            created("src/a.rs", "one\ntwo\n"),
            "--- /dev/null\n+++ b/src/a.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n"
        );
    }

    #[test]
    fn a_huge_file_is_cut_with_a_marker() {
        let content = "x\n".repeat(MAX_LINES + 50);
        let diff = created("big", &content);
        assert!(diff.ends_with("+x\n\\ (cut)\n"));
        assert_eq!(diff.matches("\n+x").count(), MAX_LINES);
        let wide = "y".repeat(MAX_BYTES);
        let diff = created("wide", &format!("{wide}\nz"));
        assert!(diff.len() <= MAX_BYTES + 64);
        assert!(diff.ends_with("\\ (cut)\n"));
    }

    #[test]
    fn a_structured_patch_gives_one_hunk_header_each() {
        let patch = json!([
            { "oldStart": 3, "oldLines": 2, "newStart": 3, "newLines": 3,
              "lines": [" keep", "-old", "+new", "+more"] },
            { "oldStart": 20, "oldLines": 1, "newStart": 21, "newLines": 1,
              "lines": ["-a", "+b"] },
        ]);
        assert_eq!(
            patched("f.txt", &patch).unwrap(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -3,2 +3,3 @@\n keep\n-old\n+new\n+more\n\
             @@ -20,1 +21,1 @@\n-a\n+b\n"
        );
    }

    #[test]
    fn a_patch_missing_fields_gives_no_diff() {
        assert_eq!(patched("f", &json!([])), None);
        assert_eq!(patched("f", &Value::Null), None);
        assert_eq!(patched("f", &json!([{ "oldStart": 1, "lines": [] }])), None);
    }

    #[test]
    fn acp_texts_diff_around_the_changed_middle() {
        let change =
            json!({ "oldText": "a\nb\nc\nd\ne\nf\ng\n", "newText": "a\nb\nc\nd\nX\nY\nf\ng\n" });
        assert_eq!(
            replaced("f.txt", &change).unwrap(),
            "--- a/f.txt\n+++ b/f.txt\n@@ -2,6 +2,7 @@\n b\n c\n d\n-e\n+X\n+Y\n f\n g\n"
        );
        let same = json!({ "oldText": "a\n", "newText": "a\n" });
        assert_eq!(replaced("f", &same), None);
        // An empty old text is a creation.
        let empty = json!({ "oldText": "", "newText": "q\n" });
        assert!(is_creation(&empty));
        assert_eq!(
            replaced("n", &empty).unwrap(),
            "--- /dev/null\n+++ b/n\n@@ -0,0 +1,1 @@\n+q\n"
        );
        assert!(!is_creation(&same));
        let new = json!({ "oldText": null, "newText": "q\n" });
        assert_eq!(
            replaced("n", &new).unwrap(),
            "--- /dev/null\n+++ b/n\n@@ -0,0 +1,1 @@\n+q\n"
        );
    }

    #[test]
    fn a_change_of_only_the_final_newline_or_line_endings_still_diffs() {
        let newline = json!({ "oldText": "a\nb\n", "newText": "a\nb" });
        assert_eq!(
            replaced("f", &newline).unwrap(),
            "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-a\n-b\n+a\n+b\n\\ No newline at end of file\n"
        );
        let endings = json!({ "oldText": "a\r\nb\r\n", "newText": "a\nb\n" });
        assert!(replaced("f", &endings).is_some());
    }

    #[test]
    fn a_structured_patch_with_absurd_starts_is_skipped() {
        let huge = json!([{ "oldStart": u64::MAX, "oldLines": 1, "newStart": 1, "newLines": 1,
              "lines": ["-a", "+b"] }]);
        assert_eq!(patched("f", &huge), None);
        let mixed = json!([
            { "oldStart": 4_294_967_295u64, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a"] },
            { "oldStart": 2, "oldLines": 1, "newStart": 2, "newLines": 1, "lines": ["-c", "+d"] },
        ]);
        assert_eq!(
            patched("f", &mixed).unwrap(),
            "--- a/f\n+++ b/f\n@@ -2,1 +2,1 @@\n-c\n+d\n"
        );
    }
}
