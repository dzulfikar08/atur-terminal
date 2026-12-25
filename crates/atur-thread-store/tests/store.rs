//! A thread's records across appends, seals, reopening and crashes.

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;

use atur_thread_store::{LIVE_RECORDS, ThreadLog};
use muxy_protocol::{
    ItemText, PromptEvent, TextEvent, ThreadEvent, ThreadRecord, TurnDiffEvent, TurnFinishedEvent,
    TurnOutcome, TurnStartedEvent,
};

type Result = std::result::Result<(), Box<dyn Error>>;

fn text(item: &str, text: &str) -> ItemText {
    ItemText {
        item: item.to_owned(),
        text: text.to_owned(),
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

fn finished() -> ThreadEvent {
    ThreadEvent::TurnFinished(TurnFinishedEvent {
        outcome: TurnOutcome::Completed,
    })
}

fn diff(diff: &str) -> ThreadEvent {
    ThreadEvent::TurnDiff(TurnDiffEvent {
        diff: diff.to_owned(),
    })
}

/// One turn: seq 1 prompt, 2 start, 3-5 text deltas and a whole text, 6-7
/// reasoning, 8-9 tool output, 10-11 diffs, 12 whole text, 13 end.
fn turn(log: &mut ThreadLog) -> std::io::Result<()> {
    let events = [
        prompt("fix it"),
        ThreadEvent::TurnStarted(TurnStartedEvent {}),
        ThreadEvent::TextDelta(text("a", "Hel")),
        ThreadEvent::TextDelta(text("a", "lo")),
        ThreadEvent::TextDelta(text("b", "Do")),
        ThreadEvent::ReasoningDelta(text("r", "thin")),
        ThreadEvent::ReasoningDelta(text("r", "king")),
        ThreadEvent::ToolOutput(text("t", "line 1\n")),
        ThreadEvent::ToolOutput(text("t", "line 2\n")),
        diff("one"),
        diff("one two"),
        ThreadEvent::Text(text("a", "Hello")),
        finished(),
    ];
    for (time, event) in events.into_iter().enumerate() {
        log.append(time as u64, event)?;
    }
    Ok(())
}

fn seqs(records: &[ThreadRecord]) -> Vec<u64> {
    records.iter().map(|record| record.seq).collect()
}

#[test]
fn live_records_survive_reopening() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(log.last_seq(), 0);
    log.append(1, prompt("one"))?;
    log.append(2, ThreadEvent::TextDelta(text("a", "x")))?;
    drop(log);

    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(log.last_seq(), 2);
    assert_eq!(log.append(3, prompt("two"))?.seq, 3);
    let page = log.latest(10)?;
    assert_eq!(seqs(&page.records), [1, 2, 3]);
    assert!(!page.more_before);
    Ok(())
}

#[test]
fn ending_a_turn_merges_deltas_and_keeps_the_last_diff() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    turn(&mut log)?;
    drop(log);

    let log = ThreadLog::open(dir.path())?;
    let records = log.latest(100)?.records;
    let events: Vec<_> = records.iter().map(|r| (r.seq, r.event.clone())).collect();
    assert_eq!(
        events,
        [
            (1, prompt("fix it")),
            (2, ThreadEvent::TurnStarted(TurnStartedEvent {})),
            // Item "a" arrived whole, so its deltas are gone; "b" never did.
            (5, ThreadEvent::TextDelta(text("b", "Do"))),
            (6, ThreadEvent::ReasoningDelta(text("r", "thinking"))),
            (8, ThreadEvent::ToolOutput(text("t", "line 1\nline 2\n"))),
            (11, diff("one two")),
            (12, ThreadEvent::Text(text("a", "Hello"))),
            (13, finished()),
        ]
    );
    assert_eq!(log.last_seq(), 13);
    Ok(())
}

#[test]
fn history_pages_across_chunks_and_the_live_log() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    for turn in 0..3_u64 {
        log.append(turn, prompt("p"))?;
        log.append(turn, ThreadEvent::Title(TextEvent { text: "t".into() }))?;
        log.append(turn, finished())?;
    }
    log.append(9, prompt("running"))?;

    let page = log.latest(4)?;
    assert_eq!(seqs(&page.records), [7, 8, 9, 10]);
    assert!(page.more_before);
    let page = log.before(7, 4)?;
    assert_eq!(seqs(&page.records), [3, 4, 5, 6]);
    assert!(page.more_before);
    let page = log.before(3, 4)?;
    assert_eq!(seqs(&page.records), [1, 2]);
    assert!(!page.more_before);
    Ok(())
}

#[test]
fn reconnecting_inside_a_merged_turn_restarts_it() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    turn(&mut log)?;
    log.append(20, prompt("next"))?;

    // The client saw the turn live up to the second reasoning delta.
    let resume = log.after(7, 100)?;
    assert_eq!(resume.restart, Some(1));
    assert_eq!(resume.records.first().map(|r| r.seq), Some(1));
    assert_eq!(resume.records.last().map(|r| r.seq), Some(14));
    assert!(!resume.more_before);

    // A client that has the whole turn gets only what followed it.
    let resume = log.after(13, 100)?;
    assert_eq!(resume.restart, None);
    assert_eq!(seqs(&resume.records), [14]);
    assert!(resume.more_before);
    assert!(!resume.more_after);

    // Up to date.
    let resume = log.after(14, 100)?;
    assert!(resume.records.is_empty());
    assert_eq!(resume.restart, None);

    // A client from a thread that had more records starts over.
    let resume = log.after(99, 2)?;
    assert_eq!(resume.restart, Some(13));
    assert_eq!(seqs(&resume.records), [13, 14]);
    Ok(())
}

#[test]
fn resuming_reports_more_records_after_a_full_page() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    for _ in 0..5 {
        log.append(0, prompt("p"))?;
    }
    let resume = log.after(1, 2)?;
    assert_eq!(seqs(&resume.records), [2, 3]);
    assert!(resume.more_after);
    Ok(())
}

#[test]
fn a_long_turn_is_sealed_in_parts() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    for _ in 0..=LIVE_RECORDS {
        log.append(0, ThreadEvent::ToolOutput(text("t", "x")))?;
    }
    drop(log);
    let log = ThreadLog::open(dir.path())?;
    let records = log.latest(10)?.records;
    // The first part merged into one record; the last delta is still live.
    assert_eq!(seqs(&records), [1, LIVE_RECORDS as u64 + 1]);
    assert_eq!(
        records[0].event,
        ThreadEvent::ToolOutput(text("t", &"x".repeat(LIVE_RECORDS)))
    );
    Ok(())
}

#[test]
fn a_torn_live_tail_is_dropped() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.append(1, prompt("kept"))?;
    drop(log);
    // A record cut off in the middle of its write.
    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.path().join("live"))?;
    file.write_all(&[200, 0, 0, 0, 0x83])?;
    drop(file);

    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(log.last_seq(), 1);
    assert_eq!(log.append(2, prompt("next"))?.seq, 2);
    drop(log);
    let log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2]);
    Ok(())
}

#[test]
fn a_crash_between_sealing_and_clearing_keeps_one_copy() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.append(1, prompt("one"))?;
    log.append(2, ThreadEvent::TextDelta(text("a", "x")))?;
    let live = fs::read(dir.path().join("live"))?;
    log.append(3, finished())?;
    drop(log);
    // The live log still holds the first two records, as if the server died
    // after writing the index entry and before clearing it.
    fs::write(dir.path().join("live"), live)?;

    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2, 3]);
    assert_eq!(log.append(4, prompt("two"))?.seq, 4);
    Ok(())
}

#[test]
fn a_chunk_without_its_index_entry_is_dropped() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.append(1, prompt("one"))?;
    log.append(2, finished())?;
    let index = fs::read(dir.path().join("index"))?;
    let live = fs::read(dir.path().join("live"))?;
    log.append(3, prompt("two"))?;
    let live_before_second_seal = fs::read(dir.path().join("live"))?;
    log.append(4, finished())?;
    drop(log);
    // The second chunk was written, but its index entry and the clearing of
    // the live log never happened.
    assert!(live.is_empty());
    fs::write(dir.path().join("index"), index)?;
    fs::write(dir.path().join("live"), live_before_second_seal)?;

    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2, 3]);
    assert_eq!(log.append(5, finished())?.seq, 4);
    drop(log);
    let log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2, 3, 4]);
    Ok(())
}

#[test]
fn removing_a_thread_deletes_its_directory() -> Result {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("thread");
    let mut log = ThreadLog::open(&path)?;
    log.append(1, finished())?;
    assert!(log.disk_bytes() > 0);
    drop(log);
    ThreadLog::remove(&path)?;
    assert!(!path.exists());
    ThreadLog::remove(&path)?;
    Ok(())
}

/// A merged chunk with more records than one page: resuming inside it
/// restarts once, and reading on with `since` moves forward every page.
#[test]
fn paging_through_a_large_merged_chunk_moves_forward() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    for i in 0..1500_u64 {
        // Two deltas per item, so sealing merges and the chunk is compacted.
        let item = format!("t{i}");
        log.append(0, ThreadEvent::ToolOutput(text(&item, "a")))?;
        log.append(0, ThreadEvent::ToolOutput(text(&item, "b")))?;
    }
    log.append(0, finished())?;

    let resume = log.after(10, 512)?;
    assert_eq!(resume.restart, Some(1));
    assert_eq!(resume.records.len(), 512);
    assert!(resume.more_after);
    let mut last = resume.records.last().map_or(0, |r| r.seq);
    let mut total = resume.records.len();
    loop {
        let (records, more) = log.since(last, 512)?;
        assert!(records.first().is_none_or(|r| r.seq > last));
        total += records.len();
        last = records.last().map_or(last, |r| r.seq);
        if !more {
            break;
        }
    }
    // 1,500 merged outputs and the end of the turn.
    assert_eq!(total, 1501);
    assert_eq!(last, log.last_seq());
    Ok(())
}

/// Sealing in the background: records appended while the seal compresses
/// stay live, survive reopening, and are sealed with the next turn.
#[test]
fn records_appended_during_a_seal_stay_live() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.push(0, prompt("one"))?;
    log.push(0, ThreadEvent::TextDelta(text("a", "x")))?;
    log.push(0, finished())?;
    assert!(log.wants_seal());
    let job = log.take_seal().ok_or("nothing to seal")?;
    assert!(log.is_sealing() && !log.wants_seal() && log.take_seal().is_none());

    log.push(0, prompt("two"))?;
    log.push(0, finished())?;
    let sealed = job.compress()?;
    log.finish_seal(Ok(sealed))?;
    assert_eq!(seqs(log.open_turn()), [4, 5]);
    // The second turn ended while the first was sealing.
    assert!(log.wants_seal());
    drop(log);

    let mut log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(log.open_turn()), [4, 5]);
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2, 3, 4, 5]);
    log.seal()?;
    assert!(log.open_turn().is_empty());
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2, 3, 4, 5]);
    Ok(())
}

#[test]
fn a_failed_seal_keeps_the_records_and_is_retried() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.push(0, prompt("one"))?;
    log.push(0, finished())?;
    let _job = log.take_seal().ok_or("nothing to seal")?;
    let failed = log.finish_seal(Err(std::io::Error::other("disk full")));
    assert!(failed.is_err());
    assert_eq!(seqs(log.open_turn()), [1, 2]);
    // Not before the retry is due.
    assert!(!log.wants_seal());
    log.sync()?;
    drop(log);
    let log = ThreadLog::open(dir.path())?;
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2]);
    Ok(())
}

/// A server stopped between a turn's end and its seal: reopening knows the
/// turn ended, and that the records may not be on disk yet.
#[test]
fn a_reopened_log_seals_a_turn_left_live() -> Result {
    let dir = tempfile::tempdir()?;
    let mut log = ThreadLog::open(dir.path())?;
    log.push(0, prompt("one"))?;
    log.push(0, finished())?;
    drop(log);

    let mut log = ThreadLog::open(dir.path())?;
    assert!(!log.is_synced());
    assert!(log.wants_seal());
    log.sync()?;
    assert!(log.is_synced());
    log.seal()?;
    assert!(log.open_turn().is_empty());
    assert_eq!(seqs(&log.latest(10)?.records), [1, 2]);

    let log = ThreadLog::open(dir.path())?;
    assert!(log.is_synced() && !log.wants_seal());
    Ok(())
}
