//! Merging a sealed chunk's records.

use std::collections::{HashMap, HashSet};

use muxy_protocol::{ItemText, ThreadEvent, ThreadRecord, truncate_event_text};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Stream {
    Text,
    Reasoning,
    Output,
}

/// Merges each item's deltas into the record of its first delta, drops text
/// deltas of items whose whole text arrived, and keeps only the last turn
/// diff. Returns the records and whether any were merged away.
pub(crate) fn compact(records: Vec<ThreadRecord>) -> (Vec<ThreadRecord>, bool) {
    let before = records.len();
    let whole: HashSet<String> = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Text(text) => Some(text.item.clone()),
            _ => None,
        })
        .collect();
    let last_diff = records
        .iter()
        .rposition(|record| matches!(record.event, ThreadEvent::TurnDiff(_)));

    let mut out: Vec<ThreadRecord> = Vec::with_capacity(records.len());
    let mut first_of: HashMap<(Stream, String), usize> = HashMap::new();
    for (position, record) in records.into_iter().enumerate() {
        let (stream, delta) = match &record.event {
            ThreadEvent::TextDelta(delta) => {
                if whole.contains(&delta.item) {
                    continue;
                }
                (Stream::Text, delta)
            }
            ThreadEvent::ReasoningDelta(delta) => (Stream::Reasoning, delta),
            ThreadEvent::ToolOutput(delta) => (Stream::Output, delta),
            ThreadEvent::TurnDiff(_) if Some(position) != last_diff => continue,
            _ => {
                out.push(record);
                continue;
            }
        };
        let key = (stream, delta.item.clone());
        if let Some(&at) = first_of.get(&key) {
            if let Some(ItemText { text, .. }) = item_text(&mut out[at].event) {
                text.push_str(&delta.text);
            }
        } else {
            first_of.insert(key, out.len());
            out.push(record);
        }
    }
    for &at in first_of.values() {
        if let Some(ItemText { text, .. }) = item_text(&mut out[at].event) {
            truncate_event_text(text);
        }
    }
    let compacted = out.len() != before;
    (out, compacted)
}

fn item_text(event: &mut ThreadEvent) -> Option<&mut ItemText> {
    match event {
        ThreadEvent::TextDelta(text)
        | ThreadEvent::ReasoningDelta(text)
        | ThreadEvent::ToolOutput(text) => Some(text),
        _ => None,
    }
}
