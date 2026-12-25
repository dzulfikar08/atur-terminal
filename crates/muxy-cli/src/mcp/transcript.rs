//! A thread's records as text for another agent: what was said in full, what
//! was done in a line each.

use std::collections::HashMap;
use std::fmt::Write;

use muxy_protocol::{
    MAX_THREAD_RECORDS, PromptEvent, ThreadEvent, ThreadPage, ThreadRecord, TurnOutcome,
};

/// The most text one page holds.
const PAGE_BYTES: usize = 24 * 1024;
/// The most of one message a page shows.
const MESSAGE_BYTES: usize = 12 * 1024;
/// The most of a tool call's title.
const TITLE_BYTES: usize = 160;
/// How many pages of records one read looks through: a long run of tool
/// calls is one message.
const PAGES: usize = 12;

struct Message {
    /// The number of its first record.
    number: u64,
    who: String,
    text: String,
}

/// The last `limit` messages before record `before`, as text; `page` reads
/// the records before a number.
pub(super) fn read(
    before: u64,
    limit: usize,
    page: impl Fn(u64, u16) -> Result<ThreadPage, String>,
) -> Result<String, String> {
    let max = u16::try_from(MAX_THREAD_RECORDS).unwrap_or(u16::MAX);
    let mut records: Vec<ThreadRecord> = Vec::new();
    let mut from = before;
    let mut older = true;
    let mut messages = Vec::new();
    for _ in 0..PAGES {
        let read = page(from, max)?;
        older = read.more_before && !read.records.is_empty();
        if let Some(first) = read.records.first() {
            from = first.seq;
        }
        records.splice(0..0, read.records);
        messages = fold(&records);
        // One more than asked for: the first may lack its beginning.
        if !older || messages.len() > limit {
            break;
        }
    }
    Ok(page_text(&messages, limit, older))
}

fn page_text(messages: &[Message], limit: usize, older: bool) -> String {
    let mut shown: Vec<String> = Vec::new();
    let mut size = 0;
    for message in messages.iter().rev().take(limit) {
        let text = format!(
            "#{} {}:\n{}",
            message.number,
            message.who,
            cut(message.text.trim(), MESSAGE_BYTES)
        );
        if size + text.len() > PAGE_BYTES && !shown.is_empty() {
            break;
        }
        size += text.len();
        shown.push(text);
    }
    if shown.is_empty() {
        return "No messages.".to_owned();
    }
    let first = messages.len() - shown.len();
    shown.reverse();
    let mut text = shown.join("\n\n");
    if first > 0 || older {
        let _ = write!(
            text,
            "\n\n(Older messages: before={})",
            messages[first].number
        );
    }
    text
}

fn cut(text: &str, room: usize) -> String {
    if text.len() <= room {
        return text.to_owned();
    }
    let mut end = room;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (cut)", &text[..end])
}

/// Who wrote a prompt: the user, or the threads it came from.
fn sender(prompt: &PromptEvent) -> String {
    let Some(from) = &prompt.from else {
        return "user".to_owned();
    };
    let names: Vec<String> = from
        .threads
        .iter()
        .map(|thread| {
            format!(
                "\"{}\" ({:016x})",
                cut(&thread.title, TITLE_BYTES),
                thread.session.get()
            )
        })
        .collect();
    format!("thread {}", names.join(", "))
}

/// Adds a message; its position.
fn say(messages: &mut Vec<Message>, number: u64, who: String, text: String) -> usize {
    messages.push(Message { number, who, text });
    messages.len() - 1
}

/// The message of the agent's reply `item`, added when it is new.
fn reply<'a>(
    messages: &mut Vec<Message>,
    replies: &mut HashMap<&'a str, usize>,
    number: u64,
    item: &'a str,
) -> usize {
    *replies
        .entry(item)
        .or_insert_with(|| say(messages, number, "agent".to_owned(), String::new()))
}

/// Adds a line on a tool call to the run of them, or begins one.
fn did(messages: &mut Vec<Message>, number: u64, line: &str) {
    if let Some(last) = messages.last_mut().filter(|last| last.who == TOOLS) {
        last.text.push('\n');
        last.text.push_str(line);
    } else {
        say(messages, number, TOOLS.to_owned(), line.to_owned());
    }
}

/// The records as messages, without what the user went back over.
fn fold(records: &[ThreadRecord]) -> Vec<Message> {
    let hidden: Vec<(u64, u64)> = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Rewound(rewound) => Some((rewound.to, record.seq)),
            _ => None,
        })
        .collect();
    let mut messages: Vec<Message> = Vec::new();
    // Where each reply's text goes, by its item.
    let mut replies: HashMap<&str, usize> = HashMap::new();
    let mut titles: HashMap<&str, &str> = HashMap::new();
    for record in records {
        if hidden
            .iter()
            .any(|(to, at)| (*to..*at).contains(&record.seq))
        {
            continue;
        }
        match &record.event {
            ThreadEvent::Prompt(prompt) => {
                let mut text = prompt.text.clone();
                if !prompt.images.is_empty() {
                    let _ = write!(text, "\n({} images)", prompt.images.len());
                }
                say(&mut messages, record.seq, sender(prompt), text);
            }
            ThreadEvent::TextDelta(delta) => {
                let index = reply(&mut messages, &mut replies, record.seq, &delta.item);
                messages[index].text.push_str(&delta.text);
            }
            ThreadEvent::Text(whole) => {
                let index = reply(&mut messages, &mut replies, record.seq, &whole.item);
                messages[index].text.clone_from(&whole.text);
            }
            ThreadEvent::PlanProposed(plan) => {
                say(
                    &mut messages,
                    record.seq,
                    "agent's plan".to_owned(),
                    plan.text.clone(),
                );
            }
            ThreadEvent::ToolStarted(tool) if tool.parent.is_none() => {
                titles.insert(&tool.item, &tool.title);
                let line = format!("- {}", one_line(&tool.title));
                did(&mut messages, record.seq, &line);
            }
            ThreadEvent::ToolFinished(tool) if !tool.ok => {
                if let Some(title) = titles.get(tool.item.as_str()) {
                    let line = format!("- failed: {}", one_line(title));
                    did(&mut messages, record.seq, &line);
                }
            }
            ThreadEvent::ApprovalRequested(approval) => {
                say(
                    &mut messages,
                    record.seq,
                    "agent asks for permission".to_owned(),
                    one_line(&approval.title),
                );
            }
            ThreadEvent::QuestionRequested(request) => {
                let texts: Vec<&str> = request.questions.iter().map(|q| q.text.as_str()).collect();
                say(
                    &mut messages,
                    record.seq,
                    "agent asks the user".to_owned(),
                    texts.join("\n"),
                );
            }
            ThreadEvent::TurnFinished(finished) => match &finished.outcome {
                TurnOutcome::Failed(failed) => {
                    say(
                        &mut messages,
                        record.seq,
                        "turn failed".to_owned(),
                        failed.reason.clone(),
                    );
                }
                TurnOutcome::Interrupted => {
                    say(
                        &mut messages,
                        record.seq,
                        "turn stopped".to_owned(),
                        "before it finished".to_owned(),
                    );
                }
                _ => {}
            },
            _ => {}
        }
    }
    messages
}

/// Who "said" the lines of tool calls.
const TOOLS: &str = "agent's tool calls";

fn one_line(text: &str) -> String {
    cut(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        TITLE_BYTES,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;
    use muxy_protocol::{ItemText, RewoundEvent};

    fn record(seq: u64, event: ThreadEvent) -> ThreadRecord {
        ThreadRecord {
            seq,
            time: 0,
            event,
        }
    }

    fn prompt(text: &str) -> ThreadEvent {
        ThreadEvent::Prompt(PromptEvent {
            text: text.to_owned(),
            images: Vec::new(),
            steer: false,
            from: None,
        })
    }

    fn part(item: &str, text: &str) -> ThreadEvent {
        ThreadEvent::TextDelta(ItemText {
            item: item.to_owned(),
            text: text.to_owned(),
        })
    }

    #[test]
    fn a_read_pages_back_without_halves_and_without_what_was_gone_back_over() {
        let records = [
            record(1, prompt("first")),
            record(2, part("a", "one ")),
            record(3, part("a", "two")),
            record(4, prompt("dropped")),
            record(
                5,
                ThreadEvent::Rewound(RewoundEvent {
                    to: 4,
                    files: false,
                    saved: None,
                    not_restored: Vec::new(),
                }),
            ),
            record(6, prompt("second")),
        ];
        // Pages of two records, so a reply is split between them.
        let page = |before: u64, _: u16| {
            let earlier: Vec<_> = records.iter().filter(|r| r.seq < before).cloned().collect();
            let from = earlier.len().saturating_sub(2);
            Ok(ThreadPage {
                records: earlier[from..].to_vec(),
                more_before: from > 0,
            })
        };
        assert_eq!(
            read(u64::MAX, 2, page).unwrap(),
            "#2 agent:\none two\n\n#6 user:\nsecond\n\n(Older messages: before=2)"
        );
        assert_eq!(read(2, 2, page).unwrap(), "#1 user:\nfirst");
    }

    #[test]
    fn a_page_is_capped_but_never_empty() {
        let long = "x".repeat(PAGE_BYTES * 2);
        let messages = fold(&[record(1, prompt(&long)), record(2, prompt(&long))]);
        let text = page_text(&messages, 10, false);
        assert!(text.len() < PAGE_BYTES + 100);
        assert!(text.contains("#2 user:"));
    }
}
