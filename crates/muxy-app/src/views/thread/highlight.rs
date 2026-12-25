//! A small tokenizer for colouring code: comments, strings, numbers,
//! keywords and types. It reads one line at a time and carries what runs on
//! into the next; it is not a parser, and unknown languages stay plain.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    Comment,
    Str,
    Number,
    Keyword,
    Type,
    Added,
    Removed,
}

pub(crate) type Spans = Vec<(Range<usize>, Token)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lang {
    Rust,
    Script,
    Json,
    Python,
    Shell,
    Toml,
    Yaml,
    Html,
    Css,
    Sql,
    Go,
    Diff,
}

/// What the line before left open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    #[default]
    Code,
    Comment,
    /// Inside a string that ends at this.
    Str(&'static str),
    /// Inside an HTML tag, past its name.
    Tag,
    /// Inside a CSS block.
    Rules,
}

const RUST: &str = "as async await break const continue crate dyn else enum extern false fn for if \
    impl in let loop match mod move mut pub ref return self Self static struct super trait true \
    type unsafe use where while";
const RUST_TYPES: &str =
    "bool char f32 f64 i8 i16 i32 i64 i128 isize str u8 u16 u32 u64 u128 usize";
const SCRIPT: &str = "abstract as async await break case catch class const continue declare \
    default delete do else enum export extends false finally for from function get if implements \
    import in instanceof interface let new null of private protected public readonly return set \
    static super switch this throw true try type typeof undefined var void while yield";
const SCRIPT_TYPES: &str = "any boolean never number object string symbol unknown";
const PYTHON: &str = "and as assert async await break class continue def del elif else except \
    False finally for from global if import in is lambda None nonlocal not or pass raise return \
    True try while with yield";
const PYTHON_TYPES: &str = "bool bytes dict float int list set str tuple";
const SHELL: &str = "case do done elif else esac exit export fi for function if in local readonly \
    return set shift source then trap unset until while";
const GO: &str = "break case chan const continue default defer else fallthrough false for func go \
    goto if import interface map nil package range return select struct switch true type var";
const GO_TYPES: &str = "any bool byte error float32 float64 int int8 int16 int32 int64 rune string \
    uint uint8 uint16 uint32 uint64 uintptr";
const SQL: &str = "add all alter and as asc begin between by cascade case check column commit \
    constraint create cross default delete desc distinct drop else end exists false foreign from \
    full group having if in index inner insert into is join key left like limit not null offset on \
    or order outer primary references returning right rollback select set table then transaction \
    trigger true union unique update using values view when where with";
const SQL_TYPES: &str = "bigint blob boolean date datetime decimal float integer json jsonb \
    numeric real serial smallint text timestamp timestamptz uuid varchar";

impl Lang {
    /// The language of a code fence's name or a file's extension.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Self::Rust,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "typescript"
            | "javascript" => Self::Script,
            "json" | "jsonc" | "json5" => Self::Json,
            "python" | "py" => Self::Python,
            "bash" | "sh" | "shell" | "zsh" | "shellscript" => Self::Shell,
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "html" | "htm" | "xml" | "svg" | "vue" => Self::Html,
            "css" | "scss" | "less" => Self::Css,
            "sql" => Self::Sql,
            "go" | "golang" => Self::Go,
            "diff" | "patch" => Self::Diff,
            _ => return None,
        })
    }

    pub(crate) fn of_path(path: &str) -> Option<Self> {
        let (_, extension) = path.rsplit_once('.')?;
        Self::named(extension)
    }

    fn line_comment(self) -> &'static [&'static str] {
        match self {
            Self::Rust | Self::Script | Self::Go | Self::Json => &["//"],
            Self::Python | Self::Shell | Self::Toml | Self::Yaml => &["#"],
            Self::Sql => &["--"],
            Self::Html | Self::Css | Self::Diff => &[],
        }
    }

    fn block_comment(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Rust | Self::Script | Self::Go | Self::Json | Self::Css | Self::Sql => {
                Some(("/*", "*/"))
            }
            Self::Html => Some(("<!--", "-->")),
            _ => None,
        }
    }

    /// The quotes that open a string, and whether it may run over lines.
    fn quotes(self) -> &'static [(&'static str, bool)] {
        match self {
            Self::Rust => &[("\"", true)],
            Self::Script | Self::Go => &[("`", true), ("\"", false), ("'", false)],
            Self::Python | Self::Toml => {
                &[("\"\"\"", true), ("'''", true), ("\"", false), ("'", false)]
            }
            Self::Shell | Self::Sql => &[("\"", true), ("'", true)],
            Self::Json | Self::Yaml | Self::Css => &[("\"", false), ("'", false)],
            Self::Html | Self::Diff => &[],
        }
    }

    fn word(self, word: &str) -> Option<Token> {
        let has = |list: &str| list.split_ascii_whitespace().any(|known| known == word);
        let (keywords, types, capitals) = match self {
            Self::Rust => (RUST, RUST_TYPES, true),
            Self::Script => (SCRIPT, SCRIPT_TYPES, true),
            Self::Python => (PYTHON, PYTHON_TYPES, true),
            Self::Go => (GO, GO_TYPES, true),
            Self::Shell => (SHELL, "", false),
            Self::Sql => {
                let lower = word.to_ascii_lowercase();
                let has = |list: &str| list.split_ascii_whitespace().any(|known| known == lower);
                return (has(SQL).then_some(Token::Keyword))
                    .or_else(|| has(SQL_TYPES).then_some(Token::Type));
            }
            Self::Json | Self::Toml | Self::Yaml => ("true false null", "", false),
            Self::Html | Self::Css | Self::Diff => ("", "", false),
        };
        if has(keywords) {
            Some(Token::Keyword)
        } else if has(types)
            || (capitals
                && word.starts_with(|c: char| c.is_uppercase())
                && word.contains(char::is_lowercase))
        {
            Some(Token::Type)
        } else {
            None
        }
    }
}

/// The spans of a whole text, in its bytes.
pub(crate) fn highlight(lang: Lang, code: &str) -> Spans {
    let mut state = State::default();
    let mut spans = Spans::new();
    let mut start = 0;
    for line in code.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        spans.extend(
            tokenize_line(lang, text, &mut state)
                .into_iter()
                .map(|(range, token)| (range.start + start..range.end + start, token)),
        );
        start += line.len();
    }
    spans
}

/// The spans of one line, in order and apart; `state` carries what stays
/// open into the next.
pub(crate) fn tokenize_line(lang: Lang, line: &str, state: &mut State) -> Spans {
    let mut spans = Spans::new();
    match lang {
        Lang::Diff => {
            let token = if line.starts_with("+++") || line.starts_with("---") {
                Some(Token::Type)
            } else if line.starts_with("@@") || line.starts_with("diff ") {
                Some(Token::Keyword)
            } else if line.starts_with('+') {
                Some(Token::Added)
            } else if line.starts_with('-') {
                Some(Token::Removed)
            } else {
                None
            };
            spans.extend(token.map(|token| (0..line.len(), token)));
        }
        Lang::Html => html_line(line, state, &mut spans),
        _ => code_line(lang, line, state, &mut spans),
    }
    spans.retain(|(range, _)| !range.is_empty());
    spans
}

/// The end of a string closing with `close`, from `from`, past it.
fn string_end(line: &str, from: usize, close: &str, escapes: bool) -> Option<usize> {
    let mut at = from;
    while at < line.len() {
        let rest = &line[at..];
        if rest.starts_with(close) {
            return Some(at + close.len());
        }
        let mut chars = rest.chars();
        let first = chars.next()?;
        at += first.len_utf8();
        if escapes && first == '\\' {
            at += chars.next().map_or(0, char::len_utf8);
        }
    }
    None
}

/// The closing quote of a Rust raw string, for the hashes it was opened with.
fn raw_close(hashes: usize) -> Option<&'static str> {
    ["\"", "\"#", "\"##", "\"###"].get(hashes).copied()
}

/// The length of a Rust raw string's opening (`r#"`), and its hashes.
fn raw_open(rest: &str) -> Option<(usize, usize)> {
    let after = rest.strip_prefix('r').or_else(|| rest.strip_prefix("br"))?;
    let hashes = after.len() - after.trim_start_matches('#').len();
    after[hashes..]
        .starts_with('"')
        .then(|| (rest.len() - after.len() + hashes + 1, hashes))
}

/// The length of a Rust character literal; `None` for a lifetime.
fn char_literal(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices().skip(1);
    let (_, first) = chars.next()?;
    if first == '\\' {
        chars.next()?;
        return chars.find(|(_, c)| *c == '\'').map(|(at, _)| at + 1);
    }
    let (at, next) = chars.next()?;
    (next == '\'').then_some(at + 1)
}

#[allow(clippy::too_many_lines, reason = "one scan with a case per token")]
fn code_line(lang: Lang, line: &str, state: &mut State, spans: &mut Spans) {
    let mut at = 0;
    match *state {
        State::Comment => {
            let close = lang.block_comment().map_or("*/", |(_, close)| close);
            match line.find(close) {
                Some(found) => {
                    at = found + close.len();
                    *state = State::Code;
                    spans.push((0..at, Token::Comment));
                }
                None => return spans.push((0..line.len(), Token::Comment)),
            }
        }
        State::Str(close) => {
            let escapes = lang != Lang::Rust || !close.ends_with('#');
            match string_end(line, 0, close, escapes) {
                Some(end) => {
                    at = end;
                    *state = State::Code;
                    spans.push((0..at, Token::Str));
                }
                None => return spans.push((0..line.len(), Token::Str)),
            }
        }
        _ => {}
    }
    // A CSS block is told apart so `name:` inside reads as a property.
    let mut rules = *state == State::Rules;
    let trimmed = line.trim_start();
    if lang == Lang::Toml && at == 0 && trimmed.starts_with('[') {
        let end = line.find('#').unwrap_or(line.len());
        spans.push((line.len() - trimmed.len()..end, Token::Type));
        at = end;
    }
    while at < line.len() {
        let rest = &line[at..];
        let Some(first) = rest.chars().next() else {
            break;
        };
        let before = line[..at].chars().next_back();
        // In shell and YAML a `#` inside a word is part of it.
        let comment = lang
            .line_comment()
            .iter()
            .any(|mark| rest.starts_with(mark))
            && (!matches!(lang, Lang::Shell | Lang::Yaml)
                || before.is_none_or(char::is_whitespace));
        if comment {
            spans.push((at..line.len(), Token::Comment));
            break;
        }
        if let Some((open, close)) = lang.block_comment()
            && rest.starts_with(open)
        {
            if let Some(found) = line[at + open.len()..].find(close) {
                let end = at + open.len() + found + close.len();
                spans.push((at..end, Token::Comment));
                at = end;
                continue;
            }
            spans.push((at..line.len(), Token::Comment));
            *state = State::Comment;
            return;
        }
        if lang == Lang::Rust {
            let boundary = before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            if boundary
                && let Some((open, hashes)) = raw_open(rest)
                && let Some(close) = raw_close(hashes)
            {
                if let Some(end) = string_end(line, at + open, close, false) {
                    spans.push((at..end, Token::Str));
                    at = end;
                    continue;
                }
                spans.push((at..line.len(), Token::Str));
                *state = State::Str(close);
                return;
            }
            if first == '\'' {
                match char_literal(rest) {
                    Some(len) => {
                        spans.push((at..at + len, Token::Str));
                        at += len;
                    }
                    None => at += 1,
                }
                continue;
            }
        }
        if let Some(&(quote, multiline)) = lang
            .quotes()
            .iter()
            .find(|(quote, _)| rest.starts_with(quote))
        {
            // YAML's apostrophes inside plain words open nothing.
            if lang == Lang::Yaml && before.is_some_and(char::is_alphanumeric) {
                at += quote.len();
                continue;
            }
            if let Some(end) = string_end(line, at + quote.len(), quote, true) {
                let key = matches!(lang, Lang::Json) && line[end..].trim_start().starts_with(':');
                spans.push((at..end, if key { Token::Type } else { Token::Str }));
                at = end;
                continue;
            }
            spans.push((at..line.len(), Token::Str));
            if multiline {
                *state = State::Str(quote);
                return;
            }
            break;
        }
        if first.is_ascii_digit()
            || (lang == Lang::Css
                && first == '#'
                && rules
                && rest[1..].starts_with(|c: char| c.is_ascii_hexdigit()))
        {
            let len = rest[1..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '%')))
                .map_or(rest.len(), |found| found + 1);
            spans.push((at..at + len, Token::Number));
            at += len;
            continue;
        }
        if first.is_alphabetic() || matches!(first, '_' | '$' | '@' | '-') {
            // Names with dashes are one word where the language has them.
            let dashed = matches!(lang, Lang::Css | Lang::Yaml | Lang::Toml | Lang::Shell);
            let len = rest[first.len_utf8()..]
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || (dashed && c == '-')))
                .map_or(rest.len(), |found| found + first.len_utf8());
            let word = &rest[..len];
            let after = rest[len..].trim_start();
            let token = match lang {
                Lang::Yaml if after.starts_with(':') => Some(Token::Type),
                Lang::Toml if after.starts_with('=') => Some(Token::Type),
                Lang::Css if word.starts_with('@') => Some(Token::Keyword),
                Lang::Css if rules && after.starts_with(':') => Some(Token::Type),
                Lang::Shell if first == '$' => Some(Token::Type),
                Lang::Shell if word.starts_with('-') && len > 1 => Some(Token::Number),
                _ => lang.word(word),
            };
            spans.extend(token.map(|token| (at..at + len, token)));
            at += len;
            continue;
        }
        if lang == Lang::Css {
            match first {
                '{' => rules = true,
                '}' => rules = false,
                _ => {}
            }
        }
        at += first.len_utf8();
    }
    *state = if rules { State::Rules } else { State::Code };
}

fn html_line(line: &str, state: &mut State, spans: &mut Spans) {
    let mut at = 0;
    while at < line.len() {
        let rest = &line[at..];
        match *state {
            State::Comment => match rest.find("-->") {
                Some(found) => {
                    spans.push((at..at + found + 3, Token::Comment));
                    at += found + 3;
                    *state = State::Code;
                }
                None => return spans.push((at..line.len(), Token::Comment)),
            },
            State::Str(close) => match rest.find(close) {
                Some(found) => {
                    spans.push((at..at + found + 1, Token::Str));
                    at += found + 1;
                    *state = State::Tag;
                }
                None => return spans.push((at..line.len(), Token::Str)),
            },
            State::Tag => {
                let Some(first) = rest.chars().next() else {
                    break;
                };
                match first {
                    '>' => {
                        *state = State::Code;
                        at += 1;
                    }
                    '"' | '\'' => {
                        let close = if first == '"' { "\"" } else { "'" };
                        if let Some(found) = rest[1..].find(close) {
                            spans.push((at..at + found + 2, Token::Str));
                            at += found + 2;
                        } else {
                            *state = State::Str(close);
                            return spans.push((at..line.len(), Token::Str));
                        }
                    }
                    c if c.is_alphabetic() => {
                        let len = rest
                            .find(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | ':' | '_')))
                            .unwrap_or(rest.len());
                        spans.push((at..at + len, Token::Type));
                        at += len;
                    }
                    other => at += other.len_utf8(),
                }
            }
            _ => {
                if rest.starts_with("<!--") {
                    spans.push((at..at + 4, Token::Comment));
                    at += 4;
                    *state = State::Comment;
                } else if let Some(name) = rest.strip_prefix('<') {
                    let skipped = usize::from(name.starts_with(['/', '!']));
                    let len = name[skipped..]
                        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | ':')))
                        .unwrap_or(name.len() - skipped);
                    if len > 0 {
                        let start = at + 1 + skipped;
                        spans.push((start..start + len, Token::Keyword));
                        at = start + len;
                        *state = State::Tag;
                    } else {
                        at += 1;
                    }
                } else {
                    at += rest.chars().next().map_or(1, char::len_utf8);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(lang: Lang, code: &str) -> Vec<(&str, Token)> {
        highlight(lang, code)
            .into_iter()
            .map(|(range, token)| (&code[range], token))
            .collect()
    }

    #[test]
    fn what_stays_open_runs_over_lines_and_lifetimes_are_not_strings() {
        use Token::*;
        assert_eq!(
            spans(
                Lang::Rust,
                "fn f<'a>(x: &'a str) /* one\ntwo */ let c = '\\n';"
            ),
            [
                ("fn", Keyword),
                ("str", Type),
                ("/* one", Comment),
                ("two */", Comment),
                ("let", Keyword),
                ("'\\n'", Str),
            ]
        );
        assert_eq!(
            spans(Lang::Python, "x = \"\"\"a\n# b\"\"\" # c"),
            [("\"\"\"a", Str), ("# b\"\"\"", Str), ("# c", Comment)]
        );
        assert_eq!(
            spans(Lang::Shell, "echo a#b $HOME # done"),
            [("$HOME", Type), ("# done", Comment)]
        );
    }

    #[test]
    fn every_language_ends_on_broken_input_without_splitting_a_character() {
        let broken = "é\"'`/* <!-- <a b=\"é r#\" '\\ \\\n -- # [ { @ $ 1é .5 ✓";
        for name in [
            "rs", "ts", "json", "py", "sh", "toml", "yaml", "html", "css", "sql", "go", "diff",
        ] {
            let lang = Lang::named(name).expect("known");
            let mut last = 0;
            for (range, _) in highlight(lang, broken) {
                assert!(range.start >= last, "{name}: spans overlap at {range:?}");
                assert!(broken.get(range.clone()).is_some(), "{name}: {range:?}");
                last = range.end;
            }
        }
    }
}
