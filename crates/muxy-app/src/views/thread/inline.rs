//! Markdown inside a line: bold, italic, strikethrough, code and links, taken
//! out of the text as the ranges they cover.
//!
//! A link's target is a web or mail address, or a file as `path` or
//! `path:line`. Nothing else becomes a link.

use std::collections::HashMap;
use std::ops::Range;

/// The most `*`, `_` or `~` spans opened inside one another: drawing walks
/// every open one at each boundary.
const MAX_DEPTH: usize = 16;
/// A line longer than this many bytes is shown as written.
const MAX_LINE: usize = 20_000;

/// Characters that show nothing or reorder what is around them, which would
/// make a link read as another one.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{3164}'
            | '\u{ffa0}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{e0000}'..='\u{e007f}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    Bold,
    Italic,
    Strike,
    Code,
}

/// What a link leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A web or mail address.
    Web(String),
    /// A file's path, decoded, and the line named apart from it.
    File(String, Option<u32>),
}

impl Target {
    /// As the one string a drawn link carries; neither part holds a NUL.
    pub(crate) fn encode(&self) -> String {
        match self {
            Self::Web(url) => url.clone(),
            Self::File(path, line) => {
                let line = line.map_or_default(|line| line.to_string());
                format!("{path}\0{line}")
            }
        }
    }

    pub(crate) fn decode(encoded: &str) -> Self {
        match encoded.split_once('\0') {
            Some((path, line)) => Self::File(path.to_owned(), line.parse().ok()),
            None => Self::Web(encoded.to_owned()),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Web(url) => f.write_str(url),
            Self::File(path, None) => f.write_str(path),
            Self::File(path, Some(line)) => write!(f, "{path}:{line}"),
        }
    }
}

/// A line's text without its markers, and what covers which of its bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rich {
    pub(crate) text: String,
    pub(crate) styles: Vec<(Range<usize>, Style)>,
    pub(crate) links: Vec<(Range<usize>, Target)>,
}

/// Whether `target` is an address the system's browser or mail app may open.
pub(crate) fn is_web_link(target: &str) -> bool {
    ["http://", "https://", "mailto:"].iter().any(|scheme| {
        target
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
            && target.len() > scheme.len()
    }) && !target
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || invisible(c))
}

/// A file target's path and line: `src/main.rs:42:7` or `a.rs#L42`.
pub(crate) fn location(target: &str) -> (&str, Option<u32>) {
    if let Some((path, anchor)) = target.split_once('#') {
        let line = anchor.strip_prefix('L').and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        });
        return (path, line);
    }
    let number = |text: &str| {
        (!text.is_empty() && text.chars().all(|c| c.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let Some((head, last)) = target.rsplit_once(':') else {
        return (target, None);
    };
    let Some(last) = number(last) else {
        return (target, None);
    };
    match head.rsplit_once(':') {
        // The last number was the column.
        Some((path, line)) if number(line).is_some() => (path, number(line)),
        _ => (head, Some(last)),
    }
}

/// The target of a path written in the text, when it surely names a file:
/// a folder and an extension, or an extension and a line.
fn path_target(word: &str) -> Option<Target> {
    let (path, line) = location(word);
    let allowed = |c: char| c.is_alphanumeric() || "._-/~@+".contains(c);
    if path.starts_with("//") || !path.chars().all(allowed) || path.split('/').any(|p| p == "..") {
        return None;
    }
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    let extension = name.rsplit_once('.').and_then(|(stem, extension)| {
        ((!stem.is_empty() || !folders.is_empty())
            && (1..=8).contains(&extension.len())
            && extension.chars().all(|c| c.is_ascii_alphanumeric())
            && extension.contains(|c: char| c.is_ascii_alphabetic()))
        .then_some(extension)
    });
    let in_folder = path.contains('/');
    let host = domain(path.split('/').next().unwrap_or(path), in_folder);
    let surely = match extension {
        Some(_) => in_folder || line.is_some(),
        None => line.is_some() && in_folder,
    };
    (surely && !host).then(|| Target::File(path.to_owned(), line))
}

/// Whether the first part of a path names a website. A folder with a dot,
/// such as `.github` or `conf.d`, is not one.
fn domain(first: &str, followed: bool) -> bool {
    let Some((name, top)) = first.rsplit_once('.') else {
        return false;
    };
    let common = [
        "biz", "blog", "com", "dev", "edu", "gov", "info", "int", "io", "net", "online", "org",
        "site", "tech", "xyz",
    ];
    // Two letters are a country's, but alone they are a file's extension.
    !name.is_empty()
        && !first.starts_with('.')
        && (common.contains(&top)
            || (followed
                && top.len() == 2
                && !matches!(top, "js" | "ts")
                && top.chars().all(|c| c.is_ascii_lowercase())))
}

/// The target of a `[text](destination)` link.
fn destination_target(destination: &str) -> Option<Target> {
    if is_web_link(destination) {
        return Some(Target::Web(destination.to_owned()));
    }
    let destination = destination.strip_prefix("file://").unwrap_or(destination);
    let (path, line) = location(destination);
    // A colon left in the path is another scheme, which opens nothing.
    if path.is_empty() || path.contains(':') || path.starts_with("//") {
        return None;
    }
    let path = percent_decoded(path)?;
    let hidden = path.chars().any(|c| c.is_control() || invisible(c));
    (!hidden && !path.split('/').any(|part| part == "..")).then_some(Target::File(path, line))
}

fn percent_decoded(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let hex = |byte: u8| char::from(byte).to_digit(16);
        if first == b'%'
            && let [high, low, tail @ ..] = after
            && let (Some(high), Some(low)) = (hex(*high), hex(*low))
        {
            bytes.push(u8::try_from(high * 16 + low).ok()?);
            rest = tail;
        } else {
            bytes.push(first);
            rest = after;
        }
    }
    String::from_utf8(bytes).ok()
}

enum Piece {
    Text(String),
    Code(String, Option<Target>),
    Link(Rich, Target),
    /// A run of `*`, `_` or `~`, with what of it is still unpaired.
    Mark {
        mark: char,
        left: usize,
        opens: bool,
        closes: bool,
    },
}

/// The URL that starts `rest`, without the punctuation that ends a sentence.
fn bare_url(rest: &str) -> Option<&str> {
    let starts = |scheme: &str| {
        rest.as_bytes()
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme.as_bytes()))
    };
    if !(starts("http://") || starts("https://")) {
        return None;
    }
    let end = rest
        .find(|c: char| {
            c.is_whitespace()
                || c.is_control()
                || invisible(c)
                || matches!(c, '<' | '>' | '`' | '"')
        })
        .unwrap_or(rest.len());
    let mut url = &rest[..end];
    // The brackets that close more than were opened, counted once.
    let extra = |open, close| {
        url.matches(close)
            .count()
            .saturating_sub(url.matches(open).count())
    };
    let (mut round, mut square) = (extra('(', ')'), extra('[', ']'));
    while let Some(last) = url.chars().next_back() {
        match last {
            ')' if round > 0 => round -= 1,
            ']' if square > 0 => square -= 1,
            '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '*' | '_' | '~' => {}
            _ => break,
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    (url.find("//").is_some_and(|at| url.len() > at + 2)).then_some(url)
}

/// The path that starts `rest`, and its target; or else how far it read,
/// where no other path starts.
fn bare_path(rest: &str) -> Result<(&str, Target), usize> {
    let mut chars = rest.char_indices().peekable();
    let mut end = rest.len();
    while let Some((at, c)) = chars.next() {
        // A colon belongs to a path only before its line number.
        let part = c.is_alphanumeric()
            || "._-/~@+#".contains(c)
            || (c == ':' && chars.peek().is_some_and(|(_, next)| next.is_ascii_digit()));
        if !part {
            end = at;
            break;
        }
    }
    let word = rest[..end].trim_end_matches(['.', ':', '#', '_', '~', '-']);
    path_target(word).map(|target| (word, target)).ok_or(end)
}

/// Where each `open` of `text` is closed.
fn pairs(text: &str, open: char, close: char) -> HashMap<usize, usize> {
    let mut pairs = HashMap::new();
    let mut opened = Vec::new();
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        if c == '\\' {
            escaped = true;
        } else if c == open {
            opened.push(at);
        } else if c == close
            && let Some(start) = opened.pop()
        {
            pairs.insert(start, at);
        }
    }
    pairs
}

/// The brackets of a text, matched once.
struct Brackets {
    square: HashMap<usize, usize>,
    round: HashMap<usize, usize>,
}

/// `[label](destination)` at byte `at` of `text`: its length, label and
/// destination.
fn markdown_link<'a>(
    text: &'a str,
    at: usize,
    brackets: &Brackets,
) -> Option<(usize, &'a str, &'a str)> {
    let label_end = *brackets.square.get(&at)?;
    let end = *brackets.round.get(&(label_end + 1))?;
    let inside = text[label_end + 2..end].trim();
    let destination = match inside.strip_prefix('<') {
        Some(angled) => angled.split_once('>')?.0,
        // A title follows a space.
        None => inside.split_once(" \"").map_or(inside, |(url, _)| url),
    };
    Some((end + 1 - at, &text[at + 1..label_end], destination))
}

#[allow(clippy::too_many_lines, reason = "one scan with a case per mark")]
fn pieces(text: &str, links: bool) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut plain = String::new();
    let mut at = 0;
    // No path starts before this: a longer word was already turned down.
    let mut no_path_before = 0;
    let brackets = (links && text.contains("](")).then(|| Brackets {
        square: pairs(text, '[', ']'),
        round: pairs(text, '(', ')'),
    });
    let push = |pieces: &mut Vec<Piece>, plain: &mut String, piece| {
        if !plain.is_empty() {
            pieces.push(Piece::Text(std::mem::take(plain)));
        }
        pieces.push(piece);
    };
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let before = text[..at].chars().next_back();
        let word_start = before.is_none_or(|c| c.is_whitespace() || "([{\"'*_~|:=".contains(c));
        match c {
            '\\' => {
                let next = rest[1..].chars().next();
                if let Some(next) = next.filter(char::is_ascii_punctuation) {
                    plain.push(next);
                    at += 2;
                } else {
                    plain.push('\\');
                    at += 1;
                }
                continue;
            }
            '`' => {
                let run = rest.len() - rest.trim_start_matches('`').len();
                let body = &rest[run..];
                if let Some(end) = closing_backticks(body, run) {
                    let mut code = &body[..end];
                    if code.len() > 2
                        && code.starts_with(' ')
                        && code.ends_with(' ')
                        && !code.trim().is_empty()
                    {
                        code = &code[1..code.len() - 1];
                    }
                    let target = links
                        .then(|| {
                            bare_url(code)
                                .filter(|url| *url == code)
                                .map(|url| Target::Web(url.to_owned()))
                                .or_else(|| path_target(code))
                        })
                        .flatten();
                    push(
                        &mut pieces,
                        &mut plain,
                        Piece::Code(code.to_owned(), target),
                    );
                    at += run * 2 + end;
                } else {
                    plain.push_str(&rest[..run]);
                    at += run;
                }
                continue;
            }
            '[' if links => {
                if let Some((len, label, destination)) = brackets
                    .as_ref()
                    .and_then(|brackets| markdown_link(text, at, brackets))
                {
                    let label = assemble(pieces_of(label));
                    // `![alt](…)` reads as a link to the picture.
                    // Not the `!` that ends a word before it.
                    let mut ahead = text[..at].chars().rev();
                    if ahead.next() == Some('!')
                        && ahead
                            .next()
                            .is_none_or(|c| c.is_whitespace() || c.is_ascii_punctuation())
                    {
                        plain.pop();
                    }
                    match destination_target(destination) {
                        Some(target) => push(&mut pieces, &mut plain, Piece::Link(label, target)),
                        None => plain.push_str(&label.text),
                    }
                    at += len;
                    continue;
                }
            }
            '<' if links => {
                // Up to the first byte no address holds, so each `<` reads
                // little.
                let end = rest[1..]
                    .find(|c: char| matches!(c, '<' | '>') || c.is_whitespace())
                    .map_or(rest.len(), |end| end + 1);
                let inside = &rest[1..end];
                if rest[end..].starts_with('>') && is_web_link(inside) {
                    push(
                        &mut pieces,
                        &mut plain,
                        Piece::Link(plain_rich(inside), Target::Web(inside.to_owned())),
                    );
                    at += inside.len() + 2;
                    continue;
                }
            }
            // `~/` starts a path.
            '*' | '_' | '~' if !rest.starts_with("~/") => {
                let run = rest.len() - rest.trim_start_matches(c).len();
                let mark = mark(c, run, before, rest[run..].chars().next());
                push(&mut pieces, &mut plain, mark);
                at += run;
                continue;
            }
            _ => {}
        }
        if links
            && before.is_none_or(|c| !c.is_alphanumeric())
            && let Some(url) = bare_url(rest)
        {
            push(
                &mut pieces,
                &mut plain,
                Piece::Link(plain_rich(url), Target::Web(url.to_owned())),
            );
            at += url.len();
            continue;
        }
        // `~name/` is another user's home, which is not looked up.
        let home = before == Some('~') && !text[..at].ends_with("~~");
        if links && word_start && !home && at >= no_path_before {
            match bare_path(rest) {
                Ok((word, target)) => {
                    push(
                        &mut pieces,
                        &mut plain,
                        Piece::Link(plain_rich(word), target),
                    );
                    at += word.len();
                    continue;
                }
                Err(read) => no_path_before = at + read,
            }
        }
        plain.push(c);
        at += c.len_utf8();
    }
    if !plain.is_empty() {
        pieces.push(Piece::Text(plain));
    }
    pieces
}

/// The pieces of a link's label, which holds no links.
fn pieces_of(label: &str) -> Vec<Piece> {
    pieces(label, false)
}

fn plain_rich(text: &str) -> Rich {
    Rich {
        text: text.to_owned(),
        ..Rich::default()
    }
}

/// Where the run of exactly `run` backticks that closes a code span starts.
fn closing_backticks(body: &str, run: usize) -> Option<usize> {
    let mut at = 0;
    while let Some(found) = body[at..].find('`') {
        let start = at + found;
        let len = body[start..].len() - body[start..].trim_start_matches('`').len();
        if len == run {
            return Some(start);
        }
        at = start + len;
    }
    None
}

/// Whether a run of marks can open or close a span, by its neighbours.
fn mark(mark: char, run: usize, before: Option<char>, after: Option<char>) -> Piece {
    let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
    let punct = |c: Option<char>| c.is_some_and(|c| c.is_ascii_punctuation());
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    let left = !space(after) && (!punct(after) || space(before) || punct(before));
    let right = !space(before) && (!punct(before) || space(after) || punct(after));
    let (mut opens, mut closes) = (left, right);
    if mark == '_' {
        opens = left && (!right || punct(before));
        closes = right && (!left || punct(after));
    }
    // `2*3*4` is arithmetic, and one `~` means "about".
    if (mark == '*' && run == 1 && word(before) && word(after)) || (mark == '~' && run != 2) {
        (opens, closes) = (false, false);
    }
    Piece::Mark {
        mark,
        left: run,
        opens,
        closes,
    }
}

/// Pairs the marks and puts the pieces together.
fn assemble(mut pieces: Vec<Piece>) -> Rich {
    // The spans found: the pieces they start and end at.
    let mut spans: Vec<(usize, usize, Style)> = Vec::new();
    // The runs that may still open a span, for `*`, `_` and `~` apart.
    let mut openers: [Vec<usize>; 3] = Default::default();
    for at in 0..pieces.len() {
        let Piece::Mark {
            mark,
            opens,
            closes,
            ..
        } = pieces[at]
        else {
            continue;
        };
        let slot = match mark {
            '*' => 0,
            '_' => 1,
            _ => 2,
        };
        let left = |pieces: &[Piece], at: usize| match pieces[at] {
            Piece::Mark { left, .. } => left,
            _ => 0,
        };
        while closes && left(&pieces, at) > 0 {
            let Some(&open) = openers[slot].last() else {
                break;
            };
            let used = if left(&pieces, open) >= 2 && left(&pieces, at) >= 2 {
                2
            } else {
                1
            };
            let style = match (mark, used) {
                ('~', _) => Style::Strike,
                (_, 2) => Style::Bold,
                _ => Style::Italic,
            };
            for index in [open, at] {
                if let Piece::Mark { left, .. } = &mut pieces[index] {
                    *left -= used;
                }
            }
            spans.push((open, at, style));
            // Marks left open inside the span stay as written.
            for stack in &mut openers {
                while stack.last().is_some_and(|&inside| inside > open) {
                    stack.pop();
                }
            }
            if left(&pieces, open) == 0 {
                openers[slot].pop();
            }
        }
        if opens && left(&pieces, at) > 0 {
            // The oldest stays as written.
            if openers[slot].len() == MAX_DEPTH {
                openers[slot].remove(0);
            }
            openers[slot].push(at);
        }
    }

    put_together(pieces, &spans)
}

/// The text of the pieces, with the `spans` found between them.
fn put_together(pieces: Vec<Piece>, spans: &[(usize, usize, Style)]) -> Rich {
    // The spans each piece ends and starts.
    let mut ending = vec![Vec::new(); pieces.len()];
    let mut starting = vec![Vec::new(); pieces.len()];
    for (span, (open, end, _)) in spans.iter().enumerate() {
        starting[*open].push(span);
        ending[*end].push(span);
    }

    let mut rich = Rich::default();
    let mut starts = vec![0; spans.len()];
    for (at, piece) in pieces.into_iter().enumerate() {
        for &span in &ending[at] {
            rich.styles
                .push((starts[span]..rich.text.len(), spans[span].2));
        }
        let start = rich.text.len();
        match piece {
            Piece::Text(text) => rich.text.push_str(&text),
            Piece::Code(code, target) => {
                rich.text.push_str(&code);
                rich.styles.push((start..rich.text.len(), Style::Code));
                if let Some(target) = target {
                    rich.links.push((start..rich.text.len(), target));
                }
            }
            Piece::Link(label, target) => {
                rich.text.push_str(&label.text);
                rich.styles.extend(
                    label
                        .styles
                        .into_iter()
                        .map(|(range, style)| (range.start + start..range.end + start, style)),
                );
                rich.links.push((start..rich.text.len(), target));
            }
            Piece::Mark { mark, left, .. } => {
                rich.text.extend(std::iter::repeat_n(mark, left));
            }
        }
        for &span in &starting[at] {
            starts[span] = rich.text.len();
        }
    }
    rich.styles
        .sort_by_key(|(range, _)| (range.start, range.end));
    rich
}

pub(crate) fn inline(text: &str) -> Rich {
    if text.len() > MAX_LINE {
        return plain_rich(text);
    }
    assemble(pieces(text, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Read = (String, Vec<(String, Style)>, Vec<(String, String)>);

    /// The text, then each style and link as what it covers.
    fn read(source: &str) -> Read {
        let rich = inline(source);
        let part = |range: &Range<usize>| rich.text[range.clone()].to_owned();
        (
            rich.text.clone(),
            rich.styles.iter().map(|(r, s)| (part(r), *s)).collect(),
            rich.links
                .iter()
                .map(|(r, t)| (part(r), t.to_string()))
                .collect(),
        )
    }

    #[test]
    fn emphasis_nests_and_names_and_arithmetic_stay_as_written() {
        let (text, styles, _) = read("**bold _and italic_** ~~gone~~ *it* ***both***");
        assert_eq!(text, "bold and italic gone it both");
        let covered: Vec<(&str, Style)> = styles.iter().map(|(t, s)| (t.as_str(), *s)).collect();
        assert_eq!(
            covered,
            [
                ("bold and italic", Style::Bold),
                ("and italic", Style::Italic),
                ("gone", Style::Strike),
                ("it", Style::Italic),
                ("both", Style::Bold),
                ("both", Style::Italic),
            ]
        );
        for plain in [
            "snake_case_names",
            "a_b and c_d",
            "2 * 3 * 4",
            "2*3*4",
            "*.rs and *.ts",
            "~5 to ~7",
            "a ** b and `x",
            "\\*not italic\\*",
        ] {
            let (text, styles, links) = read(plain);
            assert_eq!(text, plain.replace('\\', ""));
            assert!(styles.is_empty() && links.is_empty(), "{plain}: {styles:?}");
        }
        assert_eq!(read("`**not bold**`").0, "**not bold**");
    }

    #[test]
    fn only_web_mail_and_file_targets_become_links() {
        let links =
            |source: &str| -> Vec<String> { read(source).2.into_iter().map(|(_, t)| t).collect() };
        assert_eq!(
            links("See https://a.dev/x_(y)_z, (http://b.io/p). <https://c.de> [m](mailto:a@b.c)"),
            [
                "https://a.dev/x_(y)_z",
                "http://b.io/p",
                "https://c.de",
                "mailto:a@b.c"
            ]
        );
        assert_eq!(
            links("`src/main.rs:42` crates/a/__init__.py:3:9, /etc/hosts.conf main.rs:7."),
            [
                "src/main.rs:42",
                "crates/a/__init__.py:3",
                "/etc/hosts.conf",
                "main.rs:7"
            ]
        );
        assert_eq!(
            links("[a](src/a%20b.rs#L9) [b](file:///tmp/x.txt) [README](README)"),
            ["src/a b.rs:9", "/tmp/x.txt", "README"]
        );
        for none in [
            "[x](javascript:alert(1))",
            "[x](vscode://open/x)",
            "[x](ssh://host)",
            "[x](#anchor)",
            "[x](../../etc/passwd)",
            "[x](a/%2e%2e/b.rs)",
            "[x](//host/share)",
            "and/or e.g. 1.5/2.0 main.rs localhost:3000 /usr/bin ../a.rs",
        ] {
            assert_eq!(links(none), Vec::<String>::new(), "{none}");
        }
        assert!(!is_web_link("file:///etc/passwd"));
        assert!(!is_web_link("https://"));
    }

    #[test]
    fn links_say_where_they_lead_and_prose_keeps_its_marks() {
        let links =
            |source: &str| -> Vec<String> { read(source).2.into_iter().map(|(_, t)| t).collect() };
        for hidden in [
            "[a](https://a.dev/\u{202e}gpj.exe)",
            "[a](src/\u{200b}x.rs)",
            "<https://a.dev/\u{2066}x>",
        ] {
            assert!(
                links(hidden).iter().all(|t| !t.chars().any(invisible)),
                "{hidden}"
            );
        }
        assert_eq!(links("https://a.dev/\u{202e}x"), ["https://a.dev/"]);
        assert_eq!(read("Wow![a](b.rs)").0, "Wow!a");
        assert_eq!(read("![a](b.rs)").0, "a");
        assert_eq!(
            links("kompas.id/a/b.html news.co.uk/x.php"),
            Vec::<String>::new()
        );
        assert_eq!(
            links(".github/x.yml foo.d/x.conf en.lproj/a.strings see:src/a.rs ~/b/c.rs"),
            [
                ".github/x.yml",
                "foo.d/x.conf",
                "en.lproj/a.strings",
                "src/a.rs",
                "~/b/c.rs"
            ]
        );
        assert_eq!(read("这是*强调*的").1, [("强调".to_owned(), Style::Italic)]);
    }

    /// Lines that once took seconds, each near the longest that is read.
    #[test]
    fn hostile_lines_read_in_one_pass_and_longer_ones_stay_plain() {
        let fill = |unit: &str| unit.repeat(MAX_LINE / unit.len() - 16);
        let url = format!("http://a.b/{}", fill(")"));
        assert_eq!(read(&url).2[0].1, "http://a.b/");
        for unit in [":", "[", "a:", "<", "a~", "`", "](", "[a](", "http://! "] {
            let line = fill(unit);
            let (text, _, found) = read(&line);
            assert!(found.is_empty(), "{unit}");
            assert_eq!(text, line, "{unit}");
        }
        assert_eq!(read(&fill("*a* ")).1.len(), MAX_LINE / 4 - 16);
        assert!(read(&fill("*a b_ ")).1.is_empty());
        let long = format!("**b** {}", "x".repeat(MAX_LINE));
        assert_eq!(read(&long).0, long);
    }

    #[test]
    fn emphasis_stops_nesting_and_leaves_the_rest_as_written() {
        let line = format!("{}{}", "*a ".repeat(3300), "a* ".repeat(3300));
        let rich = inline(line.trim_end());
        assert_eq!(rich.styles.len(), MAX_DEPTH);
        assert_eq!(
            rich.text.matches('*').count(),
            2 * (3300 - MAX_DEPTH),
            "the unpaired marks stay"
        );
    }

    #[test]
    fn a_files_path_and_line_stay_apart_and_hidden_homes_are_not_linked() {
        let targets = |source: &str| -> Vec<Target> {
            inline(source).links.into_iter().map(|(_, t)| t).collect()
        };
        let found = targets("[a](src/c%23/x.rs#L3) [b](a%3A5)");
        assert_eq!(
            found,
            [
                Target::File("src/c#/x.rs".into(), Some(3)),
                Target::File("a:5".into(), None)
            ]
        );
        for target in found {
            assert_eq!(Target::decode(&target.encode()), target);
        }
        assert!(targets("~user/a/b.rs and ~o/x.rs").is_empty());
        assert_eq!(
            targets("~~src/a.rs~~"),
            [Target::File("src/a.rs".into(), None)]
        );
        for hidden in ['\u{34f}', '\u{115f}', '\u{fe0f}', '\u{e0041}'] {
            assert!(targets(&format!("[a](x{hidden}.rs)")).is_empty());
        }
    }
}
