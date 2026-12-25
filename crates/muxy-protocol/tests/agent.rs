//! Agent threads across builds, and the limits on what a client may send.

use std::error::Error;
use std::num::NonZeroU64;

use minicbor::Encoder;
use muxy_protocol::wire::{HEADER_LEN, Header, MessageKind, decode};
use muxy_protocol::{
    AgentDecision, AgentReply, AgentRequest, ChannelId, ErrorCode, MAX_PROMPT, MAX_THREAD_RECORDS,
    Message, ReplyBody, RequestBody, RequestId, SessionId, TextEvent, ThreadEvent, ThreadPage,
    ThreadRecord, TurnFinishedEvent, TurnOutcome,
};

fn session() -> SessionId {
    SessionId::from(NonZeroU64::MIN)
}

fn decode_frame(kind: MessageKind, payload: &[u8]) -> Result<Option<Message>, Box<dyn Error>> {
    let header = Header::new(payload.len(), ChannelId(1), kind)?;
    let mut bytes = header.to_bytes().to_vec();
    bytes.extend_from_slice(payload);
    let header = Header::from_bytes(bytes[..HEADER_LEN].try_into()?)?;
    Ok(decode(header, &bytes[HEADER_LEN..])?.map(|(_, message)| message))
}

/// A newer server reports a kind of event this build doesn't know, with data
/// and without. The other records of the message still arrive.
#[test]
fn unknown_thread_events_and_outcomes_are_kept_as_unrecognized() -> Result<(), Box<dyn Error>> {
    let mut payload = Vec::new();
    let mut e = Encoder::new(&mut payload);
    e.array(1)?.array(4)?;
    // [seq, time, event]
    e.array(3)?
        .u64(1)?
        .u64(10)?
        .array(2)?
        .u32(99)?
        .map(1)?
        .u8(0)?
        .str("new")?;
    e.array(3)?.u64(2)?.u64(11)?.u32(98)?;
    e.array(3)?
        .u64(3)?
        .u64(12)?
        .array(2)?
        .u32(16)?
        .array(1)?
        .u32(7)?;
    e.array(3)?
        .u64(4)?
        .u64(13)?
        .array(2)?
        .u32(14)?
        .array(1)?
        .str("Title")?;

    let Some(Message::ThreadRecords(records)) = decode_frame(MessageKind::ThreadRecords, &payload)?
    else {
        return Err("expected thread records".into());
    };
    let events: Vec<_> = records.into_iter().map(|r| r.event).collect();
    assert_eq!(
        events,
        [
            ThreadEvent::Unrecognized(99),
            ThreadEvent::Unrecognized(98),
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Unrecognized(7)
            }),
            ThreadEvent::Title(TextEvent {
                text: "Title".to_owned()
            }),
        ]
    );
    Ok(())
}

#[test]
fn prompts_and_answers_are_limited() {
    let check = |request: AgentRequest| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(request),
        }
        .validate()
    };
    let prompt = |text: String| AgentRequest::Prompt {
        session: session(),
        text,
        images: Vec::new(),
        steer: false,
    };
    assert_eq!(check(prompt("go".to_owned())), Ok(()));
    assert_eq!(check(prompt(" \n".to_owned())), Err(ErrorCode::BadRequest));
    assert_eq!(
        check(prompt("x".repeat(MAX_PROMPT + 1))),
        Err(ErrorCode::BadRequest)
    );
    // Images: an image alone is a prompt; their count, size and types are
    // limited.
    let png = |bytes: usize| muxy_protocol::PromptImage {
        media_type: "image/png".to_owned(),
        data: vec![1; bytes],
    };
    let with_images = |text: &str, images: Vec<muxy_protocol::PromptImage>| AgentRequest::Prompt {
        session: session(),
        text: text.to_owned(),
        images,
        steer: false,
    };
    assert_eq!(check(with_images("", vec![png(10)])), Ok(()));
    assert_eq!(
        check(with_images(
            "",
            vec![png(10); muxy_protocol::MAX_PROMPT_IMAGES + 1]
        )),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        check(with_images(
            "x",
            vec![png(muxy_protocol::MAX_PROMPT_IMAGE_BYTES / 2 + 1); 2]
        )),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        check(with_images("x", vec![png(0)])),
        Err(ErrorCode::BadRequest)
    );
    let mut tiff = png(10);
    tiff.media_type = "image/tiff".to_owned();
    assert_eq!(
        check(with_images("x", vec![tiff])),
        Err(ErrorCode::BadRequest)
    );

    let answer = |approval: &str, decision| AgentRequest::Answer {
        session: session(),
        approval: approval.to_owned(),
        decision,
    };
    assert_eq!(check(answer("7", AgentDecision::Deny)), Ok(()));
    assert_eq!(
        check(answer("", AgentDecision::Deny)),
        Err(ErrorCode::BadRequest)
    );
    // A decision from a newer client must not be guessed at.
    assert_eq!(
        check(answer("7", AgentDecision::Unrecognized(9))),
        Err(ErrorCode::Unsupported)
    );

    let page = |max| AgentRequest::History {
        session: session(),
        before: 5,
        max,
    };
    assert_eq!(check(page(1)), Ok(()));
    assert_eq!(check(page(0)), Err(ErrorCode::BadRequest));
    assert_eq!(
        check(page(
            u16::try_from(MAX_THREAD_RECORDS + 1).unwrap_or(u16::MAX)
        )),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn records_must_be_in_order_without_repeats() {
    let record = |seq| ThreadRecord {
        seq,
        time: 0,
        event: ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
    };
    let page = |records| {
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Agent(AgentReply::History(ThreadPage {
                records,
                more_before: false,
            })),
        }
        .validate()
    };
    assert_eq!(page(vec![record(1), record(2)]), Ok(()));
    assert_eq!(page(vec![record(2), record(1)]), Err(ErrorCode::BadRequest));
    assert_eq!(page(vec![record(1), record(1)]), Err(ErrorCode::BadRequest));
    assert_eq!(page(vec![record(0)]), Err(ErrorCode::BadRequest));
    // A pushed message carries at least one record.
    assert_eq!(
        Message::ThreadRecords(Vec::new()).validate(),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn agent_arguments_cannot_become_options() {
    use muxy_protocol::{
        AgentAccess, AgentProvider, OperationId, ProjectId, ServerPath, StartThread,
    };
    let start = |model: Option<&str>, resume: Option<&str>, access| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::Start(StartThread {
                plan: false,
                project: ProjectId::from_u128(1),
                operation: OperationId::from_u128(2),
                directory: ServerPath(b"/work".to_vec()),
                agent: AgentProvider::Claude,
                model: model.map(str::to_owned),
                access,
                resume: resume.map(str::to_owned),
                prompt: None,
                link: None,
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            })),
        }
        .validate()
    };
    assert_eq!(
        start(
            Some("glm-5.3[1m]"),
            Some("b2b4ed76-d9bd-4a75"),
            AgentAccess::Ask
        ),
        Ok(())
    );
    // Claude's `--resume` takes an optional value: an option here would be
    // read as a flag and could turn approvals off.
    for bad in ["--dangerously-skip-permissions", "-p", "a b", "x;rm", ""] {
        assert_eq!(
            start(None, Some(bad), AgentAccess::Ask),
            Err(ErrorCode::BadRequest),
            "{bad}"
        );
        assert_eq!(
            start(Some(bad), None, AgentAccess::Ask),
            Err(ErrorCode::BadRequest),
            "{bad}"
        );
    }
    assert_eq!(
        start(None, None, AgentAccess::Unrecognized(9)),
        Err(ErrorCode::Unsupported)
    );
}

#[test]
fn oversized_event_text_is_cut_and_refused_uncut() {
    use muxy_protocol::{ItemText, MAX_EVENT_TEXT, truncate_event_text};
    let mut text = "é".repeat(MAX_EVENT_TEXT);
    assert!(truncate_event_text(&mut text));
    assert!(text.len() <= MAX_EVENT_TEXT);
    assert!(text.ends_with("(cut)"));
    let record = |text: String| ThreadRecord {
        seq: 1,
        time: 0,
        event: ThreadEvent::ToolOutput(ItemText {
            item: "i".to_owned(),
            text,
        }),
    };
    assert_eq!(
        Message::ThreadRecords(vec![record(text)]).validate(),
        Ok(())
    );
    assert_eq!(
        Message::ThreadRecords(vec![record("x".repeat(MAX_EVENT_TEXT + 1))]).validate(),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn a_restart_comes_before_the_records() {
    use muxy_protocol::{AgentProvider, AgentState, ThreadInfo, ThreadOpened};
    let opened = |restart, first| {
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel: ChannelId(3),
                info: ThreadInfo {
                    provider: AgentProvider::Codex,
                    title: String::new(),
                    state: AgentState::Idle,
                    agent_session: None,
                    model: None,
                    pending: Vec::new(),
                    terminal: None,
                    link: None,
                    settings: None,
                    queue: muxy_protocol::QueueEvent::default(),
                    commands: Vec::new(),
                    origin: None,
                    pending_questions: Vec::new(),
                    background: muxy_protocol::BackgroundEvent::default(),
                    family: None,
                    held: None,
                },
                records: vec![ThreadRecord {
                    seq: first,
                    time: 0,
                    event: ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
                }],
                more_before: false,
                restart,
            }))),
        }
        .validate()
    };
    assert_eq!(opened(None, 5), Ok(()));
    assert_eq!(opened(Some(5), 5), Ok(()));
    assert_eq!(opened(Some(3), 5), Ok(()));
    assert_eq!(opened(Some(6), 5), Err(ErrorCode::BadRequest));
    assert_eq!(opened(Some(0), 5), Err(ErrorCode::BadRequest));
}

/// An older server's thread info has no terminal, and hand-offs keep their
/// terminal through a round trip in the layout other clients read.
#[test]
fn hand_offs_read_across_builds() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{AgentProvider, AgentState, HandedOffEvent, ThreadInfo};
    let mut payload = Vec::new();
    let mut e = Encoder::new(&mut payload);
    // [provider, title, state, agent_session, model, pending]
    e.array(6)?
        .u32(0)?
        .str("t")?
        .u32(1)?
        .str("s1")?
        .null()?
        .array(0)?;
    let info: ThreadInfo = minicbor::decode(&payload)?;
    assert_eq!(info.terminal, None);
    assert_eq!(info.provider, AgentProvider::Claude);

    let handed = ThreadInfo {
        terminal: SessionId::new(9),
        state: AgentState::Idle,
        ..info
    };
    let bytes = minicbor::to_vec(&handed)?;
    assert_eq!(minicbor::decode::<ThreadInfo>(&bytes)?, handed);

    let event = ThreadEvent::HandedOff(HandedOffEvent {
        terminal: SessionId::new(9),
    });
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    // [18, [terminal]], as the phone bridge reads it.
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(18)?
        .array(1)?
        .u64(9)?;
    assert_eq!(bytes, expected);
    Ok(())
}

fn issue() -> muxy_protocol::ThreadLink {
    muxy_protocol::ThreadLink {
        label: "ATUR-11".to_owned(),
        title: "Link agent threads to issues".to_owned(),
        url: "https://app.diatur.com/joyodigitama/issues/11".to_owned(),
    }
}

#[test]
fn links_are_limited() {
    use muxy_protocol::{
        AgentAccess, AgentProvider, LinkedEvent, MAX_LINK_LABEL, MAX_LINK_TITLE, MAX_LINK_URL,
        OperationId, ProjectId, ServerPath, StartThread, ThreadLink,
    };
    let set = |link: Option<ThreadLink>| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::SetLink {
                session: session(),
                link,
            }),
        }
        .validate()
    };
    let start = |link: ThreadLink| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::Start(StartThread {
                plan: false,
                project: ProjectId::from_u128(1),
                operation: OperationId::from_u128(2),
                directory: ServerPath(b"/work".to_vec()),
                agent: AgentProvider::Claude,
                model: None,
                access: AgentAccess::Ask,
                resume: None,
                prompt: None,
                link: Some(link),
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            })),
        }
        .validate()
    };
    let record = |link: ThreadLink| {
        Message::ThreadRecords(vec![ThreadRecord {
            seq: 1,
            time: 0,
            event: ThreadEvent::Linked(LinkedEvent { link: Some(link) }),
        }])
        .validate()
    };
    let longest = ThreadLink {
        label: "L".repeat(MAX_LINK_LABEL),
        title: "t".repeat(MAX_LINK_TITLE),
        url: format!("https://{}", "u".repeat(MAX_LINK_URL - 8)),
    };
    assert_eq!(set(Some(issue())), Ok(()));
    assert_eq!(set(None), Ok(()));
    assert_eq!(set(Some(longest.clone())), Ok(()));
    assert_eq!(start(issue()), Ok(()));
    assert_eq!(record(issue()), Ok(()));
    let bad = [
        ThreadLink {
            url: "http://app.diatur.com/issues/11".to_owned(),
            ..issue()
        },
        ThreadLink {
            url: "javascript:alert(1)".to_owned(),
            ..issue()
        },
        ThreadLink {
            url: "HTTPS://app.diatur.com".to_owned(),
            ..issue()
        },
        ThreadLink {
            label: String::new(),
            ..issue()
        },
        ThreadLink {
            label: "L".repeat(MAX_LINK_LABEL + 1),
            ..issue()
        },
        ThreadLink {
            title: "t".repeat(MAX_LINK_TITLE + 1),
            ..issue()
        },
        ThreadLink {
            url: format!("{}u", longest.url),
            ..issue()
        },
    ];
    for link in bad {
        assert_eq!(
            set(Some(link.clone())),
            Err(ErrorCode::BadRequest),
            "{link:?}"
        );
        assert_eq!(start(link.clone()), Err(ErrorCode::BadRequest), "{link:?}");
        assert_eq!(record(link), Err(ErrorCode::BadRequest));
    }
}

/// Links in the layout the phone bridge reads: `[label, title, url]`, the
/// request `[9, [session, link]]` and the event `[19, [link]]`. Older thread
/// info and starts have none.
#[test]
fn links_read_across_builds() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{
        AgentProvider, LinkedEvent, OperationId, ProjectId, ServerPath, StartThread, ThreadInfo,
    };
    let link = issue();
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(3)?
        .str(&link.label)?
        .str(&link.title)?
        .str(&link.url)?;
    assert_eq!(minicbor::to_vec(&link)?, expected);

    let request = AgentRequest::SetLink {
        session: SessionId::new(9).ok_or("session")?,
        link: Some(link.clone()),
    };
    let bytes = minicbor::to_vec(&request)?;
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, request);
    let mut expected_request = Vec::new();
    Encoder::new(&mut expected_request)
        .array(2)?
        .u32(9)?
        .array(2)?
        .u64(9)?;
    expected_request.extend_from_slice(&expected);
    assert_eq!(bytes, expected_request);

    let event = ThreadEvent::Linked(LinkedEvent {
        link: Some(link.clone()),
    });
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let mut expected_event = Vec::new();
    Encoder::new(&mut expected_event)
        .array(2)?
        .u32(19)?
        .array(1)?;
    expected_event.extend_from_slice(&expected);
    assert_eq!(bytes, expected_event);
    let cleared = ThreadEvent::Linked(LinkedEvent { link: None });
    assert_eq!(
        minicbor::decode::<ThreadEvent>(&minicbor::to_vec(&cleared)?)?,
        cleared
    );

    // [provider, title, state, agent_session, model, pending, terminal]
    let mut payload = Vec::new();
    Encoder::new(&mut payload)
        .array(7)?
        .u32(0)?
        .str("t")?
        .u32(1)?
        .null()?
        .null()?
        .array(0)?
        .null()?;
    let info: ThreadInfo = minicbor::decode(&payload)?;
    assert_eq!(info.link, None);
    let linked = ThreadInfo {
        link: Some(link.clone()),
        ..info
    };
    assert_eq!(
        minicbor::decode::<ThreadInfo>(&minicbor::to_vec(&linked)?)?,
        linked
    );

    let start = StartThread {
        plan: false,
        project: ProjectId::from_u128(1),
        operation: OperationId::from_u128(2),
        directory: ServerPath(b"/work".to_vec()),
        agent: AgentProvider::Claude,
        model: None,
        access: muxy_protocol::AgentAccess::Ask,
        resume: None,
        prompt: Some("go".to_owned()),
        link: None,
        effort: None,
        fast: false,
        images: Vec::new(),
        origin: None,
    };
    // Without a link, a start reads as an older build wrote it.
    let older = minicbor::to_vec(&start)?;
    assert_eq!(minicbor::decode::<StartThread>(&older)?, start);
    let with_link = StartThread {
        plan: false,
        link: Some(link),
        ..start
    };
    let newer = minicbor::to_vec(&with_link)?;
    assert_eq!(minicbor::decode::<StartThread>(&newer)?, with_link);
    Ok(())
}

fn image() -> muxy_protocol::ImageEvent {
    muxy_protocol::ImageEvent {
        item: "toolu_01".to_owned(),
        hash: "ab".repeat(32),
        size: 4000,
        width: 1280,
        height: 800,
        thumbnail_size: 600,
    }
}

#[test]
fn images_read_across_builds() -> Result<(), Box<dyn Error>> {
    let event = ThreadEvent::Image(image());
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    // [20, [item, hash, size, width, height, thumbnail_size]]
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(20)?
        .array(6)?
        .str("toolu_01")?
        .str(&"ab".repeat(32))?
        .u64(4000)?
        .u32(1280)?
        .u32(800)?
        .u64(600)?;
    assert_eq!(bytes, expected);
    // A build without the variant reads the same shape under its number as
    // unrecognized, as builds before images read index 20.
    // Index 99 takes two bytes in CBOR.
    let mut newer = vec![expected[0], 0x18, 99];
    newer.extend_from_slice(&expected[2..]);
    assert_eq!(
        minicbor::decode::<ThreadEvent>(&newer)?,
        ThreadEvent::Unrecognized(99)
    );

    let request = AgentRequest::Blob {
        session: session(),
        hash: "ab".repeat(32),
        thumbnail: true,
        offset: 7,
    };
    assert_eq!(
        minicbor::decode::<AgentRequest>(&minicbor::to_vec(&request)?)?,
        request
    );
    let reply = AgentReply::Blob(muxy_protocol::BlobChunk {
        offset: 7,
        total: 10,
        bytes: vec![1, 2, 3],
    });
    assert_eq!(
        minicbor::decode::<AgentReply>(&minicbor::to_vec(&reply)?)?,
        reply
    );
    Ok(())
}

#[test]
fn image_hashes_and_blob_chunks_are_checked() {
    let blob = |hash: String| AgentRequest::Blob {
        session: session(),
        hash,
        thumbnail: false,
        offset: 0,
    };
    assert_eq!(blob("ab".repeat(32)).validate(), Ok(()));
    for bad in [
        "AB".repeat(32),
        "ab".repeat(31),
        "../x".to_owned(),
        String::new(),
    ] {
        assert_eq!(blob(bad).validate(), Err(ErrorCode::BadRequest));
    }

    let record = |hash: String| ThreadRecord {
        seq: 1,
        time: 1,
        event: ThreadEvent::Image(muxy_protocol::ImageEvent { hash, ..image() }),
    };
    assert_eq!(
        muxy_protocol::validate_records(&[record("ab".repeat(32))]),
        Ok(())
    );
    assert_eq!(
        muxy_protocol::validate_records(&[record("zz".repeat(32))]),
        Err(ErrorCode::BadRequest)
    );

    let chunk = |offset: u64, total: u64, len: usize| {
        AgentReply::Blob(muxy_protocol::BlobChunk {
            offset,
            total,
            bytes: vec![0; len],
        })
        .validate()
    };
    assert_eq!(chunk(0, 10, 10), Ok(()));
    assert_eq!(chunk(10, 10, 0), Ok(()));
    assert_eq!(chunk(5, 10, 6), Err(ErrorCode::BadRequest));
    assert_eq!(chunk(u64::MAX, u64::MAX, 1), Err(ErrorCode::BadRequest));
    assert_eq!(
        chunk(0, u64::MAX, muxy_protocol::MAX_BLOB_CHUNK + 1),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn thread_lists_are_limited() {
    use muxy_protocol::{
        AgentProvider, AgentState, MAX_LINK_TITLE, MAX_LISTED_THREADS, ProjectId, ThreadListing,
    };
    let listing = |title: String| ThreadListing {
        session: session(),
        project: ProjectId::from_u128(1),
        provider: AgentProvider::Claude,
        title,
        updated: 1,
        state: AgentState::Working,
        background: 0,
        parent: None,
        pull_request: None,
    };
    let reply = |threads: Vec<ThreadListing>| {
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Agent(AgentReply::Threads(threads)),
        }
        .validate()
    };
    let full = vec![listing("t".to_owned()); MAX_LISTED_THREADS];
    assert_eq!(reply(full.clone()), Ok(()));
    let mut over = full;
    over.push(listing("t".to_owned()));
    assert_eq!(reply(over), Err(ErrorCode::BadRequest));
    assert_eq!(reply(vec![listing("t".repeat(MAX_LINK_TITLE))]), Ok(()));
    assert_eq!(
        reply(vec![listing("t".repeat(MAX_LINK_TITLE + 1))]),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn thread_settings_are_checked() {
    use muxy_protocol::{AgentAccess, ThreadSettings};
    let configure = |model: &str, effort: &str, access| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::Configure {
                session: session(),
                settings: ThreadSettings {
                    model: Some(model.to_owned()),
                    effort: Some(effort.to_owned()),
                    fast: true,
                    access,
                    plan: false,
                },
            }),
        }
        .validate()
    };
    assert_eq!(
        configure("claude-sonnet-5-5", "high", AgentAccess::Full),
        Ok(())
    );
    // An agent is started with them: nothing that reads as an option.
    assert_eq!(
        configure("--dangerously-skip-permissions", "high", AgentAccess::Full),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        configure("claude-sonnet-5-5", "high --x", AgentAccess::Full),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        configure("claude-sonnet-5-5", "high", AgentAccess::Unrecognized(9)),
        Err(ErrorCode::Unsupported)
    );
}

#[test]
fn file_searches_and_command_lists_are_limited() {
    let check = |request: AgentRequest| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(request),
        }
        .validate()
    };
    let find = |query: &str, limit: u16| AgentRequest::FindFiles {
        session: session(),
        query: query.to_owned(),
        limit,
    };
    assert_eq!(check(find("thr", 50)), Ok(()));
    assert_eq!(
        check(find(
            "thr",
            u16::try_from(muxy_protocol::MAX_FOUND_FILES + 1).unwrap_or(u16::MAX)
        )),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        check(find(&"x".repeat(muxy_protocol::MAX_FILE_QUERY + 1), 5)),
        Err(ErrorCode::BadRequest)
    );
    let command = |name: &str| muxy_protocol::AgentCommand {
        name: name.to_owned(),
        description: String::new(),
        hint: String::new(),
    };
    assert_eq!(
        muxy_protocol::validate_commands(&[command("review")]),
        Ok(())
    );
    assert_eq!(
        muxy_protocol::validate_commands(&[command("")]),
        Err(ErrorCode::BadRequest)
    );
}

fn automation_origin() -> muxy_protocol::ThreadOrigin {
    muxy_protocol::ThreadOrigin {
        label: "Nightly dependency check".to_owned(),
        trigger: "schedule".to_owned(),
        url: Some("https://app.diatur.com/automations".to_owned()),
    }
}

/// An automation's mark is `[label, trigger, url]`, field 11 of the thread's
/// info and field 12 of a start; builds before it read neither.
#[test]
fn origins_read_across_builds() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{
        AgentAccess, AgentProvider, AgentState, OperationId, ProjectId, ServerPath, StartThread,
        ThreadInfo, ThreadOrigin,
    };
    let origin = automation_origin();
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(3)?
        .str(&origin.label)?
        .str(&origin.trigger)?
        .str(origin.url.as_deref().ok_or("url")?)?;
    assert_eq!(minicbor::to_vec(&origin)?, expected);
    let manual = ThreadOrigin {
        label: "Run now".to_owned(),
        trigger: "manual".to_owned(),
        url: None,
    };
    assert_eq!(
        minicbor::decode::<ThreadOrigin>(&minicbor::to_vec(&manual)?)?,
        manual
    );

    let info = ThreadInfo {
        provider: AgentProvider::Claude,
        title: "t".to_owned(),
        state: AgentState::Idle,
        agent_session: None,
        model: None,
        pending: Vec::new(),
        terminal: None,
        link: None,
        settings: None,
        queue: muxy_protocol::QueueEvent::default(),
        commands: Vec::new(),
        origin: None,
        pending_questions: Vec::new(),
        background: muxy_protocol::BackgroundEvent::default(),
        family: None,
        held: None,
    };
    // Fields 0 to 13: the questions and the background work that follow the
    // origin are always written, and so is an empty origin as null.
    let current = minicbor::to_vec(&info)?;
    assert_eq!(current[0], 0x80 + 14);
    // A build before background work wrote fields 0 to 12 and reads as none.
    let nothing = [0x82, 0x00, 0x80];
    assert!(current.ends_with(&nothing));
    let mut older = vec![0x80 + 13];
    older.extend_from_slice(&current[1..current.len() - nothing.len()]);
    assert_eq!(minicbor::decode::<ThreadInfo>(&older)?, info);
    // A build before questions wrote fields 0 to 11 (the origin last, null
    // when there is none) and reads as no questions.
    let mut before_questions = vec![0x80 + 12];
    before_questions.extend_from_slice(&older[1..older.len() - 1]);
    assert_eq!(minicbor::decode::<ThreadInfo>(&before_questions)?, info);
    let marked = ThreadInfo {
        origin: Some(origin.clone()),
        ..info
    };
    let bytes = minicbor::to_vec(&marked)?;
    assert_eq!(minicbor::decode::<ThreadInfo>(&bytes)?, marked);
    // The questions (an empty array) and the background work follow the
    // origin.
    assert!(bytes[..bytes.len() - 1 - nothing.len()].ends_with(&expected));

    let start = StartThread {
        plan: false,
        project: ProjectId::from_u128(1),
        operation: OperationId::from_u128(2),
        directory: ServerPath(b"/work".to_vec()),
        agent: AgentProvider::Claude,
        model: None,
        access: AgentAccess::Ask,
        resume: None,
        prompt: Some("go".to_owned()),
        link: None,
        effort: None,
        fast: false,
        images: Vec::new(),
        origin: None,
    };
    let current = minicbor::to_vec(&start)?;
    assert_eq!(current[0], 0x80 + 14);
    assert_eq!(minicbor::decode::<StartThread>(&current)?, start);
    // A build before plan mode wrote fields 0 to 12 (the origin last) and
    // reads as no plan mode; so does the bridge, which still writes them.
    let mut older = vec![0x80 + 13];
    older.extend_from_slice(&current[1..current.len() - 1]);
    assert_eq!(minicbor::decode::<StartThread>(&older)?, start);
    let planned = StartThread {
        plan: true,
        ..start.clone()
    };
    let bytes = minicbor::to_vec(&planned)?;
    assert_eq!(bytes.last(), Some(&0xf5));
    assert_eq!(minicbor::decode::<StartThread>(&bytes)?, planned);
    let marked = StartThread {
        origin: Some(Box::new(origin)),
        ..start
    };
    let bytes = minicbor::to_vec(&marked)?;
    assert_eq!(minicbor::decode::<StartThread>(&bytes)?, marked);
    // The plan flag (false) follows the origin.
    assert!(bytes[..bytes.len() - 1].ends_with(&expected));
    // The bridge (apps/bridge muxy-wire.ts) writes the fields before an origin
    // as these bytes: link and effort none, fast false, no images. A null in
    // place of `fast` or `images` is not their default but a decode error.
    let mut bridge = [0xf6, 0xf6, 0xf4, 0x80].to_vec();
    bridge.extend_from_slice(&expected);
    assert!(bytes[..bytes.len() - 1].ends_with(&bridge));
    let at = bytes.len() - 1 - expected.len() - 2;
    let mut null_fast = bytes.clone();
    null_fast[at] = 0xf6;
    assert!(minicbor::decode::<StartThread>(&null_fast).is_err());
    Ok(())
}

fn start_marked(origin: muxy_protocol::ThreadOrigin) -> Result<(), ErrorCode> {
    use muxy_protocol::{
        AgentAccess, AgentProvider, OperationId, ProjectId, ServerPath, StartThread,
    };
    Message::Request {
        id: RequestId(1),
        body: RequestBody::Agent(AgentRequest::Start(StartThread {
            plan: false,
            project: ProjectId::from_u128(1),
            operation: OperationId::from_u128(2),
            directory: ServerPath(b"/work".to_vec()),
            agent: AgentProvider::Claude,
            model: None,
            access: AgentAccess::Ask,
            resume: None,
            prompt: None,
            link: None,
            effort: None,
            fast: false,
            images: Vec::new(),
            origin: Some(Box::new(origin)),
        })),
    }
    .validate()
}

fn opened_marked(origin: muxy_protocol::ThreadOrigin) -> Result<(), ErrorCode> {
    use muxy_protocol::{AgentProvider, AgentState, ThreadInfo, ThreadOpened};
    Message::Reply {
        id: RequestId(1),
        body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
            channel: ChannelId(3),
            info: ThreadInfo {
                provider: AgentProvider::Codex,
                title: String::new(),
                state: AgentState::Idle,
                agent_session: None,
                model: None,
                pending: Vec::new(),
                terminal: None,
                link: None,
                settings: None,
                queue: muxy_protocol::QueueEvent::default(),
                commands: Vec::new(),
                origin: Some(origin),
                pending_questions: Vec::new(),
                background: muxy_protocol::BackgroundEvent::default(),
                family: None,
                held: None,
            },
            records: Vec::new(),
            more_before: false,
            restart: None,
        }))),
    }
    .validate()
}

#[test]
fn origins_are_limited() {
    use muxy_protocol::{MAX_LINK_URL, MAX_ORIGIN_LABEL, ThreadOrigin};
    let longest = ThreadOrigin {
        label: "L".repeat(MAX_ORIGIN_LABEL),
        trigger: "webhook".to_owned(),
        url: Some(format!("https://{}", "u".repeat(MAX_LINK_URL - 8))),
    };
    for good in [
        automation_origin(),
        longest.clone(),
        ThreadOrigin {
            trigger: "issue".to_owned(),
            url: None,
            ..automation_origin()
        },
        ThreadOrigin {
            trigger: "manual".to_owned(),
            ..automation_origin()
        },
    ] {
        assert_eq!(start_marked(good.clone()), Ok(()), "{good:?}");
        assert_eq!(opened_marked(good.clone()), Ok(()), "{good:?}");
    }
    let bad = [
        ThreadOrigin {
            label: String::new(),
            ..automation_origin()
        },
        ThreadOrigin {
            label: "L".repeat(MAX_ORIGIN_LABEL + 1),
            ..automation_origin()
        },
        ThreadOrigin {
            trigger: "cron".to_owned(),
            ..automation_origin()
        },
        ThreadOrigin {
            trigger: String::new(),
            ..automation_origin()
        },
        ThreadOrigin {
            url: Some("http://app.diatur.com".to_owned()),
            ..automation_origin()
        },
        ThreadOrigin {
            url: Some("javascript:alert(1)".to_owned()),
            ..automation_origin()
        },
        ThreadOrigin {
            url: Some(format!("{}u", longest.url.clone().unwrap_or_default())),
            ..automation_origin()
        },
    ];
    for origin in bad {
        let again = origin.clone();
        assert_eq!(
            start_marked(origin),
            Err(ErrorCode::BadRequest),
            "{again:?}"
        );
        assert_eq!(opened_marked(again), Err(ErrorCode::BadRequest));
    }
}

fn question() -> muxy_protocol::QuestionRequest {
    use muxy_protocol::{Question, QuestionOption, QuestionRequest};
    QuestionRequest {
        id: "q1".to_owned(),
        item: None,
        questions: vec![Question {
            header: "Database".to_owned(),
            text: "Which one?".to_owned(),
            options: vec![QuestionOption {
                label: "SQLite".to_owned(),
                description: "One file".to_owned(),
            }],
            multi_select: true,
            allow_text: true,
        }],
    }
}

#[test]
fn questions_read_across_builds() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{QuestionAnswer, QuestionResolvedEvent};
    // [24, [id, item, [[header, text, [[label, description]], multi, text]]]]
    let event = ThreadEvent::QuestionRequested(question());
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(24)?
        .array(3)?
        .str("q1")?
        .null()?
        .array(1)?
        .array(5)?
        .str("Database")?
        .str("Which one?")?
        .array(1)?
        .array(2)?
        .str("SQLite")?
        .str("One file")?
        .bool(true)?
        .bool(true)?;
    assert_eq!(bytes, expected);

    // [25, [id, answered]]
    let resolved = ThreadEvent::QuestionResolved(QuestionResolvedEvent {
        id: "q1".to_owned(),
        answered: false,
    });
    let bytes = minicbor::to_vec(&resolved)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, resolved);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(25)?
        .array(2)?
        .str("q1")?
        .bool(false)?;
    assert_eq!(bytes, expected);

    // [18, [session, question, answers]]; declined is a null.
    let answer = AgentRequest::AnswerQuestion {
        session: session(),
        question: "q1".to_owned(),
        answers: Some(vec![QuestionAnswer {
            selected: vec!["SQLite".to_owned()],
            text: Some("or Postgres".to_owned()),
        }]),
    };
    let bytes = minicbor::to_vec(&answer)?;
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, answer);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(18)?
        .array(3)?
        .u64(1)?
        .str("q1")?
        .array(1)?
        .array(2)?
        .array(1)?
        .str("SQLite")?
        .str("or Postgres")?;
    assert_eq!(bytes, expected);
    let decline = AgentRequest::AnswerQuestion {
        session: session(),
        question: "q1".to_owned(),
        answers: None,
    };
    assert_eq!(
        minicbor::decode::<AgentRequest>(&minicbor::to_vec(&decline)?)?,
        decline
    );
    Ok(())
}

#[test]
fn questions_and_answers_are_limited() {
    use muxy_protocol::{
        MAX_QUESTION_OPTIONS, MAX_QUESTION_TEXT, MAX_QUESTIONS, QuestionAnswer, QuestionOption,
        QuestionRequest,
    };
    assert_eq!(question().validate(), Ok(()));
    let invalid = |change: &dyn Fn(&mut QuestionRequest)| {
        let mut request = question();
        change(&mut request);
        request.validate()
    };
    assert_eq!(
        invalid(&|r| r.id.clear()),
        Err(ErrorCode::BadRequest),
        "a question needs an ID"
    );
    assert_eq!(
        invalid(&|r| r.questions.clear()),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        invalid(&|r| r.questions = vec![question().questions.remove(0); MAX_QUESTIONS + 1]),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        invalid(&|r| r.questions[0].options = vec![
            QuestionOption {
                label: "a".to_owned(),
                description: String::new(),
            };
            MAX_QUESTION_OPTIONS + 1
        ]),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        invalid(&|r| r.questions[0].text = "x".repeat(MAX_QUESTION_TEXT + 1)),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        invalid(&|r| r.questions[0].options[0].label.clear()),
        Err(ErrorCode::BadRequest)
    );

    let answer = |answers: Option<Vec<QuestionAnswer>>| {
        AgentRequest::AnswerQuestion {
            session: session(),
            question: "q1".to_owned(),
            answers,
        }
        .validate()
    };
    assert_eq!(answer(None), Ok(()));
    let typed = |text: &str| QuestionAnswer {
        selected: Vec::new(),
        text: Some(text.to_owned()),
    };
    assert_eq!(answer(Some(vec![typed("Postgres")])), Ok(()));
    assert_eq!(
        answer(Some(vec![QuestionAnswer::default()])),
        Err(ErrorCode::BadRequest),
        "an answer picks an option or has text"
    );
    assert_eq!(
        answer(Some(vec![typed("  ")])),
        Err(ErrorCode::BadRequest),
        "blank text is no answer"
    );
    assert_eq!(
        answer(Some(vec![typed("x"); MAX_QUESTIONS + 1])),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        answer(Some(vec![QuestionAnswer {
            selected: Vec::new(),
            text: Some("x".repeat(MAX_QUESTION_TEXT + 1)),
        }])),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        AgentRequest::AnswerQuestion {
            session: session(),
            question: String::new(),
            answers: None,
        }
        .validate(),
        Err(ErrorCode::BadRequest)
    );

    // Records of a thread carry the same limits.
    let record = |request: QuestionRequest| ThreadRecord {
        seq: 1,
        time: 1,
        event: ThreadEvent::QuestionRequested(request),
    };
    assert_eq!(
        muxy_protocol::validate_records(&[record(question())]),
        Ok(())
    );
    let mut bad = question();
    bad.questions.clear();
    assert_eq!(
        muxy_protocol::validate_records(&[record(bad)]),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn plan_mode_reads_across_builds() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{AgentAccess, ItemText, ThreadSettings};
    // A peer from before plan mode sends settings without field 4.
    let access = minicbor::to_vec(AgentAccess::Full)?;
    let mut old = Vec::new();
    Encoder::new(&mut old)
        .array(4)?
        .str("claude-sonnet-5-5")?
        .null()?
        .bool(false)?;
    old.extend_from_slice(&access);
    let settings = minicbor::decode::<ThreadSettings>(&old)?;
    assert!(!settings.plan);
    assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5-5"));
    let on = ThreadSettings {
        plan: true,
        ..settings
    };
    assert_eq!(
        minicbor::decode::<ThreadSettings>(&minicbor::to_vec(&on)?)?,
        on
    );

    // [26, [item, text]]
    let event = ThreadEvent::PlanProposed(ItemText {
        item: "p1".to_owned(),
        text: "# Plan".to_owned(),
    });
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(26)?
        .array(2)?
        .str("p1")?
        .str("# Plan")?;
    assert_eq!(bytes, expected);
    Ok(())
}

#[test]
fn an_agent_option_without_plan_support_reads_as_none() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{AgentOption, AgentProvider};
    // A server from before the field sends the first five fields only
    // (provider, available, reason, models, commands).
    let mut old = Vec::new();
    {
        let mut encoder = Encoder::new(&mut old);
        encoder.array(5)?;
        encoder.encode(AgentProvider::Claude)?;
        encoder.bool(true)?.null()?.array(0)?.array(0)?;
    }
    let option = minicbor::decode::<AgentOption>(&old)?;
    assert!(!option.plan);
    let on = AgentOption {
        plan: true,
        ..option
    };
    assert_eq!(
        minicbor::decode::<AgentOption>(&minicbor::to_vec(&on)?)?,
        on
    );
    Ok(())
}

#[test]
fn background_tasks_reach_peers_before_and_after_them() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{BackgroundEvent, BackgroundTask, MAX_BACKGROUND_TASKS, ToolKind};
    let task = BackgroundTask {
        id: "b1".to_owned(),
        kind: ToolKind::Command,
        title: "Run the tests".to_owned(),
    };
    let event = ThreadEvent::Background(BackgroundEvent {
        count: 1,
        tasks: vec![task.clone()],
    });
    // [31, [count, [[id, kind, title]]]]
    let bytes = minicbor::to_vec(&event)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(31)?
        .array(2)?
        .u32(1)?
        .array(1)?
        .array(3)?
        .str("b1")?
        .u32(0)?
        .str("Run the tests")?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let check = |count: u32, tasks: usize| {
        muxy_protocol::validate_background(&BackgroundEvent {
            count,
            tasks: vec![task.clone(); tasks],
        })
    };
    assert_eq!(check(100, MAX_BACKGROUND_TASKS), Ok(()));
    assert_eq!(
        check(100, MAX_BACKGROUND_TASKS + 1),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(check(1, 2), Err(ErrorCode::BadRequest));
    Ok(())
}

#[test]
fn a_listing_without_background_work_reads_as_none() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{AgentProvider, AgentState, ProjectId, ThreadListing};
    let new = ThreadListing {
        session: session(),
        project: ProjectId::from_u128(1),
        provider: AgentProvider::Claude,
        title: "t".to_owned(),
        updated: 1,
        state: AgentState::Idle,
        background: 0,
        parent: None,
        pull_request: None,
    };
    // A server from before the field sends the same array without its end.
    let mut old = minicbor::to_vec(&new)?;
    assert_eq!((old[0], old.pop()), (0x87, Some(0)));
    old[0] = 0x86;
    assert_eq!(minicbor::decode::<ThreadListing>(&old)?, new);
    Ok(())
}

#[test]
fn proposed_plans_are_limited_like_other_texts() {
    use muxy_protocol::{ItemText, MAX_EVENT_TEXT};
    let record = |len: usize| ThreadRecord {
        seq: 1,
        time: 1,
        event: ThreadEvent::PlanProposed(ItemText {
            item: "p1".to_owned(),
            text: "x".repeat(len),
        }),
    };
    assert_eq!(
        muxy_protocol::validate_records(&[record(MAX_EVENT_TEXT)]),
        Ok(())
    );
    assert_eq!(
        muxy_protocol::validate_records(&[record(MAX_EVENT_TEXT + 1)]),
        Err(ErrorCode::BadRequest)
    );
}

#[test]
fn context_usage_and_notices_keep_their_numbers() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{CompactedEvent, Usage, UsageLimitEvent};
    // A peer before the context fields sends the first three fields only.
    let mut old = Vec::new();
    Encoder::new(&mut old)
        .array(3)?
        .u64(1200)?
        .u64(800)?
        .u64(90)?;
    let usage = minicbor::decode::<Usage>(&old)?;
    assert_eq!((usage.context_tokens, usage.context_window), (0, 0));

    // [27, [automatic, tokens_before]]
    let event = ThreadEvent::Compacted(CompactedEvent {
        automatic: true,
        tokens_before: 167_000,
    });
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(27)?
        .array(2)?
        .bool(true)?
        .u64(167_000)?;
    assert_eq!(bytes, expected);

    // [28, [reached, used_percent, resets_at]]
    let event = ThreadEvent::UsageLimit(UsageLimitEvent {
        reached: false,
        used_percent: 85,
        resets_at: 1_796_010_000,
    });
    let bytes = minicbor::to_vec(&event)?;
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(28)?
        .array(3)?
        .bool(false)?
        .u8(85)?
        .u64(1_796_010_000)?;
    assert_eq!(bytes, expected);
    Ok(())
}

/// A rename is agent request 19 with the session and the title; a title a
/// user typed is one non-blank line of limited length.
#[test]
fn a_thread_title_is_request_19_and_limited() -> Result<(), Box<dyn Error>> {
    let request = AgentRequest::SetTitle {
        session: session(),
        title: "Fix login".to_owned(),
    };
    let bytes = minicbor::to_vec(&request)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(19)?
        .array(2)?
        .u64(1)?
        .str("Fix login")?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, request);

    let check = |title: &str| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::SetTitle {
                session: session(),
                title: title.to_owned(),
            }),
        }
        .validate()
    };
    assert_eq!(check("Fix login"), Ok(()));
    assert_eq!(
        check(&"é".repeat(muxy_protocol::MAX_THREAD_TITLE / 2)),
        Ok(())
    );
    for refused in [
        "",
        "   ",
        "two\nlines",
        "tab\there",
        "evil\u{202E}gpj",
        "zero\u{200B}width",
        "\u{2066}isolate\u{2069}",
        "\u{FEFF}bom",
        &"x".repeat(muxy_protocol::MAX_THREAD_TITLE + 1),
    ] {
        assert_eq!(check(refused), Err(ErrorCode::BadRequest), "{refused:?}");
    }
    Ok(())
}

/// A build from before subagents wrote a `ToolStarted` without `parent`
/// (field 3), and a newer one may send a tool kind this build doesn't know.
#[test]
fn a_tool_call_without_a_parent_reads_and_an_unknown_kind_is_kept() -> Result<(), Box<dyn Error>> {
    let mut payload = Vec::new();
    let mut e = Encoder::new(&mut payload);
    e.array(1)?.array(2)?;
    // [seq, time, [6, [item, kind, title]]]: the shape before `parent`.
    e.array(3)?.u64(1)?.u64(10)?.array(2)?.u32(6)?;
    e.array(3)?.str("call-1")?.u32(7)?.str("Explore")?;
    e.array(3)?.u64(2)?.u64(11)?.array(2)?.u32(6)?;
    e.array(3)?.str("call-2")?.u32(99)?.str("New")?;

    let Some(Message::ThreadRecords(records)) = decode_frame(MessageKind::ThreadRecords, &payload)?
    else {
        return Err("expected thread records".into());
    };
    let tools: Vec<_> = records
        .into_iter()
        .filter_map(|record| match record.event {
            ThreadEvent::ToolStarted(tool) => Some((tool.kind, tool.parent)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            (muxy_protocol::ToolKind::Subagent, None),
            (muxy_protocol::ToolKind::Unrecognized(99), None),
        ]
    );
    Ok(())
}

/// Rewind is agent request 20 and fork 21; the restore flag and the new text
/// of a rewind have defaults, and a rewind of record 0 can't be real.
#[test]
fn rewind_and_fork_are_requests_20_and_21() -> Result<(), Box<dyn Error>> {
    let rewind = AgentRequest::Rewind {
        session: session(),
        prompt: 12,
        restore_files: true,
        text: Some("Use a cookie".to_owned()),
    };
    let bytes = minicbor::to_vec(&rewind)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(20)?
        .array(4)?
        .u64(1)?
        .u64(12)?
        .bool(true)?
        .str("Use a cookie")?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, rewind);

    // A client that sends the session and the prompt only rewinds the
    // conversation and keeps the files.
    let mut short = Vec::new();
    Encoder::new(&mut short)
        .array(2)?
        .u32(20)?
        .array(2)?
        .u64(1)?
        .u64(12)?;
    assert_eq!(
        minicbor::decode::<AgentRequest>(&short)?,
        AgentRequest::Rewind {
            session: session(),
            prompt: 12,
            restore_files: false,
            text: None,
        }
    );

    let fork = AgentRequest::Fork {
        session: session(),
        at_record: 18,
    };
    let bytes = minicbor::to_vec(&fork)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(21)?
        .array(2)?
        .u64(1)?
        .u64(18)?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, fork);

    let check = |request: AgentRequest| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(request),
        }
        .validate()
    };
    let rewind = |prompt: u64, text: Option<&str>| AgentRequest::Rewind {
        session: session(),
        prompt,
        restore_files: false,
        text: text.map(str::to_owned),
    };
    assert_eq!(check(rewind(12, None)), Ok(()));
    assert_eq!(check(rewind(12, Some("edited"))), Ok(()));
    assert_eq!(check(rewind(0, None)), Err(ErrorCode::BadRequest));
    assert_eq!(check(rewind(12, Some("  "))), Err(ErrorCode::BadRequest));
    assert_eq!(
        check(rewind(12, Some(&"x".repeat(MAX_PROMPT + 1)))),
        Err(ErrorCode::BadRequest)
    );
    assert_eq!(
        check(AgentRequest::Fork {
            session: session(),
            at_record: 0,
        }),
        Err(ErrorCode::BadRequest)
    );
    Ok(())
}

/// The checkpoint of a prompt is event 29 and a rewind event 30; both name an
/// earlier record, and a peer before the flags reads them as off.
#[test]
fn checkpoints_and_rewinds_keep_their_numbers() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{CheckpointEvent, RewoundEvent};
    // [29, [prompt, files, rewind, fork]]
    let event = ThreadEvent::Checkpoint(CheckpointEvent {
        prompt: 12,
        files: true,
        rewind: true,
        fork: false,
    });
    let bytes = minicbor::to_vec(&event)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(29)?
        .array(4)?
        .u64(12)?
        .bool(true)?
        .bool(true)?
        .bool(false)?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);

    let mut only_the_prompt = Vec::new();
    Encoder::new(&mut only_the_prompt)
        .array(2)?
        .u32(29)?
        .array(1)?
        .u64(12)?;
    assert_eq!(
        minicbor::decode::<ThreadEvent>(&only_the_prompt)?,
        ThreadEvent::Checkpoint(CheckpointEvent {
            prompt: 12,
            ..CheckpointEvent::default()
        })
    );

    // [30, [to, files, saved, not_restored]]
    let event = ThreadEvent::Rewound(RewoundEvent {
        to: 12,
        files: true,
        saved: Some("refs/atur/threads/2a/before-revert-3-1".to_owned()),
        not_restored: vec!["logs".to_owned()],
    });
    let bytes = minicbor::to_vec(&event)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(30)?
        .array(4)?
        .u64(12)?
        .bool(true)?
        .str("refs/atur/threads/2a/before-revert-3-1")?
        .array(1)?
        .str("logs")?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<ThreadEvent>(&bytes)?, event);

    let at = |seq: u64, event: ThreadEvent| ThreadRecord {
        seq,
        time: 1,
        event,
    };
    let checkpoint = |prompt: u64| {
        ThreadEvent::Checkpoint(CheckpointEvent {
            prompt,
            ..CheckpointEvent::default()
        })
    };
    let rewound = |to: u64| {
        ThreadEvent::Rewound(RewoundEvent {
            to,
            files: false,
            saved: None,
            not_restored: Vec::new(),
        })
    };
    assert_eq!(
        muxy_protocol::validate_records(&[at(5, checkpoint(4)), at(9, rewound(4))]),
        Ok(())
    );
    for refused in [
        at(5, checkpoint(0)),
        at(5, checkpoint(5)),
        at(5, checkpoint(6)),
        at(5, rewound(0)),
        at(5, rewound(5)),
        at(5, rewound(6)),
    ] {
        assert_eq!(
            muxy_protocol::validate_records(&[refused]),
            Err(ErrorCode::BadRequest)
        );
    }
    Ok(())
}

#[test]
fn a_rewound_event_without_the_list_of_what_was_left_reads_as_complete()
-> Result<(), Box<dyn Error>> {
    use muxy_protocol::RewoundEvent;
    // A server from before the list of what wasn't restored sends three
    // fields: nothing was left out.
    let mut old = Vec::new();
    Encoder::new(&mut old)
        .array(2)?
        .u32(30)?
        .array(3)?
        .u64(12)?
        .bool(true)?
        .str("refs/atur/threads/2a/before-revert-3-1")?;
    assert_eq!(
        minicbor::decode::<ThreadEvent>(&old)?,
        ThreadEvent::Rewound(RewoundEvent {
            to: 12,
            files: true,
            saved: Some("refs/atur/threads/2a/before-revert-3-1".to_owned()),
            not_restored: Vec::new(),
        })
    );
    Ok(())
}

/// Restoring the files a restore saved is agent request 22; the reference
/// has to be one of a thread's copies.
#[test]
fn restoring_saved_files_is_request_22() -> Result<(), Box<dyn Error>> {
    let saved = "refs/atur/threads/2a/before-revert-3-1796000001300";
    let request = AgentRequest::RestoreFiles {
        session: session(),
        saved: saved.to_owned(),
    };
    let bytes = minicbor::to_vec(&request)?;
    let mut expected = Vec::new();
    Encoder::new(&mut expected)
        .array(2)?
        .u32(22)?
        .array(2)?
        .u64(1)?
        .str(saved)?;
    assert_eq!(bytes, expected);
    assert_eq!(minicbor::decode::<AgentRequest>(&bytes)?, request);

    let check = |saved: &str| {
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::RestoreFiles {
                session: session(),
                saved: saved.to_owned(),
            }),
        }
        .validate()
    };
    assert_eq!(check(saved), Ok(()));
    for refused in [
        "",
        "refs/heads/main",
        "refs/atur/threads/../../heads/main",
        "refs/atur/threads/2a/a b",
        "refs/atur/threads/2a/a\nb",
        &format!("refs/atur/threads/{}", "x".repeat(1000)),
    ] {
        assert_eq!(check(refused), Err(ErrorCode::BadRequest), "{refused:?}");
    }
    Ok(())
}

#[test]
fn an_agent_option_without_rewind_support_reads_as_none() -> Result<(), Box<dyn Error>> {
    use muxy_protocol::{AgentHistory, AgentOption, AgentProvider};
    // The six fields of a server from before rewinding.
    let mut old = Vec::new();
    {
        let mut encoder = Encoder::new(&mut old);
        encoder.array(6)?;
        encoder.encode(AgentProvider::Claude)?;
        encoder.bool(true)?.null()?.array(0)?.array(0)?.bool(true)?;
    }
    let option = minicbor::decode::<AgentOption>(&old)?;
    assert!(option.plan);
    assert_eq!(option.history, AgentHistory::default());
    let on = AgentOption {
        history: AgentHistory {
            rewind: true,
            fork: true,
        },
        ..option
    };
    let bytes = minicbor::to_vec(&on)?;
    assert_eq!(minicbor::decode::<AgentOption>(&bytes)?, on);
    // Field 6 is a struct of its own: [rewind, fork].
    let mut history = Vec::new();
    Encoder::new(&mut history)
        .array(2)?
        .bool(true)?
        .bool(false)?;
    assert_eq!(
        minicbor::decode::<AgentHistory>(&history)?,
        AgentHistory {
            rewind: true,
            fork: false,
        }
    );
    // A peer that sends no flags of it reads as none.
    let mut empty = Vec::new();
    Encoder::new(&mut empty).array(0)?;
    assert_eq!(
        minicbor::decode::<AgentHistory>(&empty)?,
        AgentHistory::default()
    );
    Ok(())
}
