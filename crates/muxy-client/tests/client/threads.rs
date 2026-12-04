//! An agent thread through the client, against a real agent CLI. Run with
//! `ATUR_REAL_AGENT=codex|claude|agy cargo test -p muxy-client --test client
//! a_real_agent_thread -- --ignored`.

use super::{Fixture, TIMEOUT, TestResult};
use muxy_client::ThreadStreamEvent;
use muxy_protocol::{
    AgentAccess, AgentProvider, OperationId, ServerPath, StartThread, ThreadEvent, ThreadRecord,
};
use std::time::Instant;

#[test]
#[ignore = "needs an agent CLI, signed in; set ATUR_REAL_AGENT"]
fn a_real_agent_thread() -> TestResult {
    let agent = match std::env::var("ATUR_REAL_AGENT").as_deref() {
        Ok("claude") => AgentProvider::Claude,
        Ok("agy") => AgentProvider::Antigravity,
        _ => AgentProvider::Codex,
    };
    let fixture = Fixture::new()?;
    let connection = fixture.connect()?;
    let client = &connection.client;
    assert!(client.supports_agent_threads());
    let offered = client.list_agents()?;
    assert!(
        offered
            .iter()
            .any(|option| option.provider == agent && option.available)
    );

    let info = client.start_thread(StartThread {
        plan: false,
        project: fixture.registry.home_project(),
        operation: OperationId::new(),
        directory: ServerPath(fixture.directory.as_os_str().as_encoded_bytes().to_vec()),
        agent,
        model: None,
        access: AgentAccess::Ask,
        resume: None,
        prompt: Some("Reply with exactly the word pong and nothing else.".into()),
        link: None,
        effort: None,
        fast: false,
        images: Vec::new(),
        origin: None,
    })?;
    let (opened, link) = client.open_thread(info.id, 50, None)?;
    let mut records: Vec<ThreadRecord> = opened.records;
    let finished = |records: &[ThreadRecord]| {
        records
            .iter()
            .any(|record| matches!(record.event, ThreadEvent::TurnFinished(_)))
    };
    let deadline = Instant::now() + TIMEOUT * 12;
    while !finished(&records) {
        assert!(Instant::now() < deadline, "no turn end: {records:#?}");
        match link.recv() {
            Some(ThreadStreamEvent::Records(more)) => {
                if let Some(last) = more.last() {
                    link.ack(last.seq);
                }
                records.extend(more);
            }
            Some(ThreadStreamEvent::Closed(reason)) => return Err(reason.into()),
            None => return Err("the channel ended".into()),
        }
    }
    let reply: String = records
        .iter()
        .filter_map(|record| match &record.event {
            ThreadEvent::Text(text) | ThreadEvent::TextDelta(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reply.to_lowercase().contains("pong"), "reply: {reply}");
    // Numbers only grow, with no repeats.
    assert!(records.windows(2).all(|pair| pair[0].seq < pair[1].seq));

    let page = client.thread_history(info.id, u64::MAX, 10)?;
    assert!(!page.records.is_empty());
    link.close();
    client.interrupt_thread(info.id)?;
    Ok(())
}

#[test]
fn thread_links_are_checked_before_they_leave_and_need_a_thread() -> TestResult {
    use muxy_client::ClientError;
    use muxy_protocol::{ErrorCode, SessionId, ThreadLink};
    let fixture = Fixture::new()?;
    let connection = fixture.connect()?;
    let client = &connection.client;
    let unknown = SessionId::new(1).ok_or("zero session")?;
    let issue = ThreadLink {
        label: "ATUR-11".into(),
        title: "Link agent threads to issues".into(),
        url: "https://app.diatur.com/atur/issues/11".into(),
    };
    if !client.supports_agent_threads() {
        // No agent can start here, so the server offers no threads.
        assert!(matches!(
            client.set_thread_link(unknown, Some(issue)),
            Err(ClientError::Invalid(ErrorCode::Unsupported))
        ));
        return Ok(());
    }
    let plain = ThreadLink {
        url: "http://app.diatur.com/atur/issues/11".into(),
        ..issue.clone()
    };
    assert!(matches!(
        client.set_thread_link(unknown, Some(plain)),
        Err(ClientError::Invalid(ErrorCode::BadRequest))
    ));
    assert!(matches!(
        client.set_thread_link(unknown, Some(issue)),
        Err(ClientError::Server(error)) if error.code == ErrorCode::UnknownSession
    ));
    Ok(())
}

#[test]
fn renaming_a_thread_needs_a_title_and_a_thread() -> TestResult {
    use muxy_client::ClientError;
    use muxy_protocol::{ErrorCode, SessionId};
    let fixture = Fixture::new()?;
    let connection = fixture.connect()?;
    let client = &connection.client;
    let unknown = SessionId::new(1).ok_or("zero session")?;
    if !client.supports_agent_threads() {
        assert!(matches!(
            client.rename_thread(unknown, "Fix login".into()),
            Err(ClientError::Invalid(ErrorCode::Unsupported))
        ));
        return Ok(());
    }
    for refused in ["", "  ", "two\nlines"] {
        assert!(
            matches!(
                client.rename_thread(unknown, refused.into()),
                Err(ClientError::Invalid(ErrorCode::BadRequest))
            ),
            "{refused:?}"
        );
    }
    assert!(matches!(
        client.rename_thread(unknown, "Fix login".into()),
        Err(ClientError::Server(error)) if error.code == ErrorCode::UnknownSession
    ));
    Ok(())
}

#[test]
fn thread_images_need_a_hash_and_a_thread() -> TestResult {
    use muxy_client::ClientError;
    use muxy_protocol::{ErrorCode, SessionId};
    let fixture = Fixture::new()?;
    let connection = fixture.connect()?;
    let client = &connection.client;
    let unknown = SessionId::new(1).ok_or("zero session")?;
    let hash = "ab".repeat(32);
    if !client.supports_agent_threads() {
        assert!(matches!(
            client.read_thread_image(unknown, &hash, true),
            Err(ClientError::Invalid(ErrorCode::Unsupported))
        ));
        return Ok(());
    }
    assert!(matches!(
        client.read_thread_image(unknown, "../../etc/passwd", true),
        Err(ClientError::Invalid(ErrorCode::BadRequest))
    ));
    assert!(matches!(
        client.read_thread_image(unknown, &hash, false),
        Err(ClientError::Server(error)) if error.code == ErrorCode::UnknownSession
    ));
    Ok(())
}

#[test]
fn rewinding_and_forking_need_real_records_and_a_thread() -> TestResult {
    use muxy_client::ClientError;
    use muxy_protocol::{ErrorCode, SessionId};
    let fixture = Fixture::new()?;
    let connection = fixture.connect()?;
    let client = &connection.client;
    let unknown = SessionId::new(1).ok_or("zero session")?;
    if !client.supports_agent_threads() {
        assert!(matches!(
            client.rewind_thread(unknown, 3, false, None),
            Err(ClientError::Invalid(ErrorCode::Unsupported))
        ));
        return Ok(());
    }
    // Record 0 can't exist and a blank edit isn't a prompt: refused before
    // the server is asked.
    for refused in [
        client.rewind_thread(unknown, 0, false, None),
        client.rewind_thread(unknown, 3, false, Some("  ".into())),
    ] {
        assert!(matches!(
            refused,
            Err(ClientError::Invalid(ErrorCode::BadRequest))
        ));
    }
    assert!(matches!(
        client.fork_thread(unknown, 0),
        Err(ClientError::Invalid(ErrorCode::BadRequest))
    ));
    assert!(matches!(
        client.rewind_thread(unknown, 3, true, Some("edited".into())),
        Err(ClientError::Server(error)) if error.code == ErrorCode::UnknownSession
    ));
    assert!(matches!(
        client.fork_thread(unknown, 3),
        Err(ClientError::Server(error)) if error.code == ErrorCode::UnknownSession
    ));
    Ok(())
}
