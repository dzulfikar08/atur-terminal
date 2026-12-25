use std::num::NonZeroU64;

use crate::{
    AttachSnapshot, ChannelId, Color, Cursor, ErrorCode, ErrorReply, ExitReason, HistoryCursor,
    HistoryPage, InputModes, Message, MetadataEvent, Modes, Modifiers, MouseAction, MouseButton,
    MouseEvent, ReplyBody, RequestBody, RequestId, Row, Run, ScreenFrame, SearchMatch, SearchPage,
    SearchSource, ServerPath, SessionId, Size, Style, TerminalColors, V2,
};

impl Message {
    pub fn samples() -> Vec<Self> {
        let session = SessionId::from(NonZeroU64::MIN);
        let channel = ChannelId(1);
        let size = Size { cols: 4, rows: 1 };
        let directory = ServerPath(b"/tmp".to_vec());
        let rows = vec![Row {
            index: 0,
            runs: vec![Run {
                text: "Muxy".to_owned(),
                width: 4,
                style: Style {
                    fg: Color::Rgb(80, 180, 240),
                    bg: Color::Indexed(0),
                    bold: true,
                    ..Style::default()
                },
            }],
        }];
        let cursor = sample_cursor();
        let modes = Modes {
            application_cursor_keys: true,
            bracketed_paste: true,
        };

        let mut samples = vec![
            Self::CellSize(crate::CellSize::default()),
            hello_sample(),
            Self::Request {
                id: RequestId(1),
                body: RequestBody::CreateSession {
                    project: crate::ProjectId::from_u128(1),
                    operation: crate::OperationId::from_u128(2),
                    directory: directory.clone(),
                    size,
                },
            },
            Self::FrameAck { channel, seq: 1 },
            hello_reply_sample(),
            Self::VersionUnsupported,
            Self::Reply {
                id: RequestId(2),
                body: ReplyBody::Attached {
                    snapshot: Box::new(AttachSnapshot {
                        graphics: crate::Graphics::default(),
                        prompts: vec![0],
                        channel,
                        size,
                        rows: rows.clone(),
                        cursor,
                        modes,
                        title: "Muxy".to_owned(),
                        directory,
                        history: Vec::new(),
                        history_cursor: None,
                        history_total: 0,
                    }),
                    process: None,
                },
            },
            Self::SessionEnded {
                session,
                reason: ExitReason::Exited(0),
            },
            Self::Fatal(ErrorReply {
                code: ErrorCode::BadRequest,
                message: "expected hello".to_owned(),
            }),
            Self::Input(b"pwd\r".to_vec()),
            Self::Frame(ScreenFrame {
                size,
                graphics: None,
                seq: 1,
                reset: true,
                rows,
                cursor,
                modes,
            }),
            Self::Metadata(MetadataEvent::Title("Muxy".to_owned())),
        ];
        let snapshot = samples.iter().find_map(|message| match message {
            Self::Reply {
                body: ReplyBody::Attached { snapshot, .. },
                ..
            } => Some(*snapshot.clone()),
            _ => None,
        });
        samples.extend(exec_samples());
        samples.extend(git_samples());
        samples.extend(git_review_samples());
        samples.extend(files_samples().into_iter().chain(file_chunk_samples()));
        samples.extend(snapshot.into_iter().flat_map(history_samples));
        samples.extend(input_samples().into_iter().chain(terminal_input_samples()));
        samples.extend(acknowledged_input_samples());
        samples.extend(search_samples(session, channel));
        samples.extend(color_samples());
        samples.extend(settings_samples());
        samples.extend(project_samples());
        samples.extend(close_samples());
        terminal_metadata_samples(&mut samples);
        samples.extend(activity_samples(session));
        samples.extend(remote_samples().into_iter().chain(screen_samples(channel)));
        samples
    }
}

fn screen_samples(channel: ChannelId) -> [Message; 5] {
    [
        Message::Request {
            id: RequestId(50),
            body: RequestBody::OpenScreen,
        },
        Message::Reply {
            id: RequestId(50),
            body: ReplyBody::ScreenOpened(channel),
        },
        Message::ScreenData(b"RFB 003.008\n".to_vec()),
        Message::ScreenData(Vec::new()),
        Message::ScreenClosed("wayvnc stopped".into()),
    ]
}

fn remote_samples() -> Vec<Message> {
    let device = crate::DeviceId::from_u128(3);
    let credential = crate::DeviceCredential {
        device,
        token: [7; 32],
    };
    let settings = crate::RemoteAccessSettings {
        enabled: true,
        port: crate::DEFAULT_REMOTE_PORT,
    };
    let mut messages = vec![Message::Changed {
        topic: crate::Topic::RemoteAccess,
        revision: 7,
    }];
    for body in [
        RequestBody::IdentifyClient(crate::ClientKind::Mobile),
        RequestBody::Authenticate(credential),
        RequestBody::Pair(crate::PairRequest {
            secret: [5; 16],
            name: "Phone".into(),
        }),
        RequestBody::ReadRemoteAccess,
        RequestBody::WriteRemoteAccess(settings),
        RequestBody::StartPairing,
        RequestBody::StartPairingWithHosts(vec!["box.example.com".into(), "203.0.113.7".into()]),
        RequestBody::CancelPairing,
        RequestBody::RevokeDevice(device),
        RequestBody::SetDeviceScreen(device, true),
        RequestBody::OfferUdp,
        RequestBody::ReadAddresses,
    ] {
        messages.push(Message::Request {
            id: RequestId(40),
            body,
        });
    }
    for body in [
        ReplyBody::Authenticated,
        ReplyBody::Paired(crate::Paired {
            credential,
            server: crate::ServerIdentity::from_u128(4),
            name: "Mac".into(),
        }),
        ReplyBody::RemoteAccess(crate::RemoteAccessState {
            revision: 7,
            settings,
            status: crate::ListenerStatus::Listening,
            pairing_expires_at: Some(300),
            devices: vec![crate::PairedDevice {
                id: device,
                name: "Phone".into(),
                paired_at: 100,
                last_seen: Some(200),
                connected: true,
                screen: true,
            }],
        }),
        ReplyBody::Pairing(crate::PairingOffer {
            invite: crate::PairingInvite {
                hosts: vec!["192.168.1.5".into(), "mac.local".into()],
                port: crate::DEFAULT_REMOTE_PORT,
                fingerprint: [1; 32],
                secret: [5; 16],
            },
            expires_at: 300,
        }),
        ReplyBody::UdpOffer(crate::UdpOffer {
            port: 60001,
            key: [9; 32],
        }),
        ReplyBody::Addresses(crate::ServerAddresses {
            hosts: vec!["192.168.1.5".into(), "100.64.0.9".into()],
            port: crate::DEFAULT_REMOTE_PORT,
        }),
        ReplyBody::Error(ErrorReply {
            code: ErrorCode::Unauthorized,
            message: "unauthorized".into(),
        }),
    ] {
        messages.push(Message::Reply {
            id: RequestId(40),
            body,
        });
    }
    messages
}

fn search_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(6),
            body: RequestBody::Search {
                source: SearchSource::Live(channel),
                query: "Muxy".into(),
                ignore_case: false,
                before: HistoryCursor(0),
                max_results: 500,
            },
        },
        Message::Request {
            id: RequestId(7),
            body: RequestBody::Search {
                source: SearchSource::Saved(session),
                query: "muxy".into(),
                ignore_case: true,
                before: HistoryCursor(42),
                max_results: 100,
            },
        },
        Message::Reply {
            id: RequestId(6),
            body: ReplyBody::SearchPage(SearchPage {
                matches: vec![SearchMatch {
                    row: 100,
                    start: 2,
                    end: 6,
                }],
                next: Some(HistoryCursor(42)),
                total_rows: 100,
                scanned_rows: 2000,
            }),
        },
    ]
}

fn history_samples(mut snapshot: AttachSnapshot) -> Vec<Message> {
    snapshot.history.clone_from(&snapshot.rows);
    snapshot.history_total = 2;
    snapshot.history_cursor = Some(HistoryCursor(42));
    vec![
        Message::Metadata(MetadataEvent::ScreenPrompts {
            seq: 1,
            rows: vec![0],
        }),
        Message::Metadata(MetadataEvent::History { total_rows: 5000 }),
        Message::Request {
            id: RequestId(3),
            body: RequestBody::HistoryPage {
                channel: snapshot.channel,
                before: HistoryCursor(42),
                max_rows: 500,
            },
        },
        Message::Request {
            id: RequestId(41),
            body: RequestBody::ClearScreen(snapshot.channel),
        },
        Message::Reply {
            id: RequestId(41),
            body: ReplyBody::ScreenCleared,
        },
        Message::Request {
            id: RequestId(4),
            body: RequestBody::SavedHistoryPage {
                session: SessionId::from(NonZeroU64::MIN),
                before: HistoryCursor(0),
                max_rows: 200,
            },
        },
        Message::Reply {
            id: RequestId(3),
            body: ReplyBody::HistoryPage(HistoryPage {
                prompts: vec![0],
                rows: snapshot.history.clone(),
                next: None,
                total_rows: 2,
                screen: None,
            }),
        },
        Message::Reply {
            id: RequestId(5),
            body: ReplyBody::Attached {
                snapshot: Box::new(snapshot),
                process: None,
            },
        },
    ]
}

fn color_samples() -> [Message; 2] {
    [
        Message::Request {
            id: RequestId(8),
            body: RequestBody::SetTerminalColors(TerminalColors {
                foreground: [0xc9, 0xc2, 0xd9],
                background: [0x19, 0x17, 0x1f],
                cursor: [0xc3, 0x70, 0xd3],
                ansi: [[0x12, 0x34, 0x56]; 16],
                palette: std::collections::BTreeMap::from([(196, [0xab, 0xcd, 0xef])]),
                cursor_style: Some(crate::CursorShape::Bar),
                cursor_blink: Some(false),
            }),
        },
        Message::Reply {
            id: RequestId(8),
            body: ReplyBody::TerminalColorsSet,
        },
    ]
}

fn input_samples() -> [Message; 2] {
    [
        Message::Mouse(MouseEvent {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            column: 3,
            row: 1,
            scroll: None,
            modifiers: Modifiers {
                shift: false,
                alt: true,
                ctrl: false,
            },
        }),
        Message::Metadata(MetadataEvent::InputModes(InputModes {
            mouse_tracking: true,
            alternate_scroll: false,
            focus_events: true,
        })),
    ]
}

fn terminal_input_samples() -> [Message; 4] {
    [
        crate::TerminalInput::Key(crate::KeyEvent {
            key: "a".into(),
            text: "A".into(),
            action: crate::KeyAction::Repeat,
            modifiers: crate::KeyModifiers::SHIFT,
            consumed_modifiers: crate::KeyModifiers::SHIFT,
            unshifted_codepoint: u32::from('a'),
            option_as_alt: true,
        }),
        crate::TerminalInput::Paste(b"one\ntwo".to_vec()),
        crate::TerminalInput::Focus(true),
        crate::TerminalInput::ClearScreen,
    ]
    .map(Message::TerminalInput)
}

fn settings_samples() -> Vec<Message> {
    let settings = crate::ServerSettingsDoc {
        default_shell: Some(ServerPath(b"/bin/bash".to_vec())),
        history_budget_bytes: 16 * 1024 * 1024,
        shell_integration: true,
    };
    let mut messages = vec![Message::ServerRestarting];
    for body in [
        RequestBody::ReadServerSettings,
        RequestBody::WriteServerSettings(settings.clone()),
        RequestBody::StopServer,
        RequestBody::StopServerIfIdle,
    ] {
        messages.push(Message::Request {
            id: RequestId(25),
            body,
        });
    }
    for body in [
        ReplyBody::ServerSettings(settings),
        ReplyBody::ServerSettingsWritten,
        ReplyBody::ServerStopping,
        ReplyBody::ServerBusy,
    ] {
        messages.push(Message::Reply {
            id: RequestId(25),
            body,
        });
    }
    messages
}

fn hello_reply_sample() -> Message {
    Message::HelloReply {
        versions: vec![V2],
        server: crate::ServerInfo {
            build: crate::BuildInfo {
                version: "fixture".into(),
                compatibility: crate::COMPATIBILITY,
                protocol: crate::SUPPORTED.to_vec(),
            },
            instance: 1,
        },
        features: vec![crate::Feature(1)],
    }
}

fn hello_sample() -> Message {
    Message::Hello { versions: vec![V2] }
}

fn sample_cursor() -> Cursor {
    Cursor {
        shape: crate::CursorShape::default(),
        row: 0,
        col: 3,
        visible: true,
    }
}

fn terminal_metadata_samples(samples: &mut Vec<Message>) {
    samples.push(Message::SessionMetadata {
        session: NonZeroU64::MIN.into(),
        metadata: crate::SessionMetadata {
            title: "Finished task".into(),
            directory: ServerPath(b"/tmp".to_vec()),
            process: None,
        },
    });
    samples.push(Message::Progress {
        session: SessionId::from(NonZeroU64::MIN),
        progress: crate::SessionProgress {
            progress: Some(crate::TerminalProgress {
                state: crate::ProgressState::Running,
                percent: Some(42),
            }),
            completed: 2,
        },
    });
    samples.push(Message::Metadata(MetadataEvent::CursorBlinking(true)));
    samples.push(Message::Metadata(MetadataEvent::ClipboardWrite(
        "copied text".into(),
    )));
    samples.push(Message::Metadata(MetadataEvent::Links {
        seq: 1,
        rows: vec![crate::LinkRow {
            row: 0,
            spans: vec![crate::LinkSpan {
                start: 0,
                end: 4,
                uri: "https://example.com".into(),
            }],
        }],
    }));
}

fn changed_samples() -> [Message; 2] {
    [(crate::Topic::Catalog, 1), (crate::Topic::Sessions, 2)]
        .map(|(topic, revision)| Message::Changed { topic, revision })
}

#[allow(clippy::too_many_lines, reason = "one sample per project message")]
fn project_samples() -> Vec<Message> {
    use crate::{
        CatalogPage, OperationId, ProjectDescriptor, ProjectId, ProjectIntent, ProjectMutation,
        ProjectSession, ProjectSessions, ServerIdentity, SessionInfo, SessionStatus,
    };
    let project = ProjectDescriptor {
        id: ProjectId::from_u128(1),
        home: false,
        name: "Example".into(),
        directory: ServerPath(b"/tmp".to_vec()),
        icon: None,
        logo: None,
        color: "#808080".into(),
        kind: None,
        parent_id: None,
    };
    let operation = OperationId::from_u128(2);
    let mut samples = vec![
        Message::Request {
            id: RequestId(5),
            body: RequestBody::IdentifyClient(crate::ClientKind::Desktop),
        },
        Message::Reply {
            id: RequestId(5),
            body: ReplyBody::ClientIdentified(crate::SessionClient {
                id: crate::ClientId::from_u128(4),
                kind: crate::ClientKind::Desktop,
            }),
        },
        Message::Request {
            id: RequestId(1),
            body: RequestBody::ReadCatalog {
                after: None,
                revision: None,
            },
        },
        Message::Request {
            id: RequestId(2),
            body: RequestBody::MutateProject(ProjectIntent {
                operation,
                mutation: ProjectMutation::Create(project.clone()),
            }),
        },
        Message::Request {
            id: RequestId(3),
            body: RequestBody::ListProjectSessions {
                project: project.id,
                after: None,
                revision: None,
            },
        },
        Message::Request {
            id: RequestId(4),
            body: RequestBody::CancelCreation(operation),
        },
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Catalog(CatalogPage {
                server: ServerIdentity::from_u128(3),
                home: project.id,
                revision: 1,
                projects: vec![ProjectDescriptor {
                    home: true,
                    ..project.clone()
                }],
                next: None,
                legacy_home: Some(project.id),
            }),
        },
        Message::Reply {
            id: RequestId(2),
            body: ReplyBody::ProjectMutated { revision: 1 },
        },
        Message::Reply {
            id: RequestId(3),
            body: ReplyBody::ProjectSessions(ProjectSessions {
                revision: 1,
                sessions: vec![ProjectSession {
                    info: SessionInfo {
                        id: SessionId::from(NonZeroU64::MIN),
                        project: project.id,
                        directory: project.directory,
                    },
                    status: SessionStatus::Live,
                    owner: Some(crate::SessionClient {
                        id: crate::ClientId::from_u128(4),
                        kind: crate::ClientKind::Desktop,
                    }),
                    attached: true,
                    thread: None,
                }],
                next: None,
            }),
        },
        Message::Reply {
            id: RequestId(4),
            body: ReplyBody::CreationCancelled,
        },
    ];
    samples.extend(changed_samples());
    samples.push(prune_worktree_sample());
    samples
}

fn prune_worktree_sample() -> Message {
    Message::Request {
        id: RequestId(6),
        body: RequestBody::MutateProject(crate::ProjectIntent {
            operation: crate::OperationId::from_u128(2),
            mutation: crate::ProjectMutation::PruneWorktree(crate::ProjectId::from_u128(1)),
        }),
    }
}

fn close_samples() -> Vec<Message> {
    let operation = crate::OperationId::from_u128(2);
    vec![
        Message::Request {
            id: RequestId(41),
            body: RequestBody::AttachWithoutResize(SessionId::from(NonZeroU64::MIN)),
        },
        Message::Request {
            id: RequestId(99),
            body: RequestBody::SyncSessionReferences {
                owner: Some(operation),
                revision: 1,
                sessions: vec![SessionId::from(NonZeroU64::MIN)],
            },
        },
        Message::Request {
            id: RequestId(99),
            body: RequestBody::CloseSession {
                session: SessionId::from(NonZeroU64::MIN),
                operation,
            },
        },
        Message::Reply {
            id: RequestId(99),
            body: ReplyBody::SessionReferencesSynced,
        },
        Message::Reply {
            id: RequestId(99),
            body: ReplyBody::SessionClosed,
        },
    ]
}

fn git_samples() -> Vec<Message> {
    let mut samples = vec![
        Message::GitChanged {
            project: crate::ProjectId::from_u128(1),
        },
        Message::Request {
            id: RequestId(100),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::Summary,
            }),
        },
        Message::Request {
            id: RequestId(101),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::BranchDiff {
                    base: "main".into(),
                    line_limit: Some(800),
                },
            }),
        },
        Message::Request {
            id: RequestId(103),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::PullRequest(crate::GitPullRequestAction::UpdateBranch {
                    number: 42,
                    expected_head: "def456".into(),
                }),
            }),
        },
        Message::Reply {
            id: RequestId(100),
            body: ReplyBody::Git(crate::GitReply::Changes(vec![crate::GitFile {
                path: ServerPath(b"file\xff".to_vec()),
                original_path: None,
                index: b'?',
                worktree: b'?',
                added: None,
                removed: None,
            }])),
        },
        Message::Reply {
            id: RequestId(104),
            body: ReplyBody::Git(crate::GitReply::Diff(crate::GitDiff {
                rows: Vec::new(),
                additions: 0,
                deletions: 0,
                truncated: false,
                binary: true,
            })),
        },
    ];
    samples.extend(git_upstream_samples());
    samples
}

/// Samples for reviewing and applying AI-drafted commits and pull requests.
fn git_review_samples() -> Vec<Message> {
    let destination = crate::GitPushDestination {
        remote: "origin".into(),
        branch: "feature".into(),
    };
    vec![
        Message::Request {
            id: RequestId(102),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::ChangesPreview {
                    line_limit: Some(800),
                },
            }),
        },
        Message::Reply {
            id: RequestId(102),
            body: ReplyBody::Git(crate::GitReply::ChangesPreview(Box::new(
                crate::GitChangesPreview {
                    branch: Some("feature".into()),
                    head: Some("abc123".into()),
                    tree: "def456".into(),
                    diff: crate::GitRawDiff {
                        diff: "diff --git a/file b/file\n".into(),
                        truncated: false,
                    },
                    files: vec![crate::GitPreviewFile {
                        path: ServerPath(b"file".to_vec()),
                        added: Some(1),
                        removed: Some(0),
                        untracked: true,
                    }],
                    destination: Some(destination.clone()),
                },
            ))),
        },
        Message::Request {
            id: RequestId(104),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::CommitAll {
                    message: "Message".into(),
                    expected_head: Some("abc123".into()),
                    expected_tree: "def456".into(),
                },
            }),
        },
        Message::Request {
            id: RequestId(107),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::StagedPreview {
                    line_limit: Some(800),
                },
            }),
        },
        Message::Request {
            id: RequestId(108),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::CommitStaged {
                    message: "Message".into(),
                    expected_head: Some("abc123".into()),
                    expected_tree: "def456".into(),
                },
            }),
        },
        Message::Request {
            id: RequestId(105),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::PublishBranch {
                    branch: "feature".into(),
                    destination,
                },
            }),
        },
        Message::Request {
            id: RequestId(106),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::SwitchToBase("main".into()),
            }),
        },
        Message::Reply {
            id: RequestId(106),
            body: ReplyBody::Git(crate::GitReply::BaseSwitch(
                crate::GitBaseSwitch::CheckedOutElsewhere(ServerPath(b"/tmp/main".to_vec())),
            )),
        },
    ]
}

/// Samples for a branch's commits against its upstream.
fn git_upstream_samples() -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(109),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::UpstreamStat,
            }),
        },
        Message::Reply {
            id: RequestId(109),
            body: ReplyBody::Git(crate::GitReply::UpstreamStat(Some(
                crate::GitUpstreamStat {
                    reference: "origin/main".into(),
                    files: 3,
                    additions: 120,
                    deletions: 45,
                },
            ))),
        },
        Message::Request {
            id: RequestId(110),
            body: RequestBody::Git(crate::GitRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::GitAction::RemoteUrl,
            }),
        },
        Message::Reply {
            id: RequestId(110),
            body: ReplyBody::Git(crate::GitReply::RemoteUrl(Some(
                "git@github.com:owner/repo.git".into(),
            ))),
        },
    ]
}

fn activity_samples(session: SessionId) -> Vec<Message> {
    let mut samples = agent_samples(session, ChannelId(1));
    samples.extend([
        Message::Changed {
            topic: crate::Topic::Activity,
            revision: 42,
        },
        Message::Request {
            id: RequestId(1),
            body: RequestBody::ReadActivity,
        },
        Message::Request {
            id: RequestId(2),
            body: RequestBody::AcknowledgeActivity(vec![1]),
        },
        Message::Request {
            id: RequestId(3),
            body: RequestBody::ClaimActivity(vec![1]),
        },
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Activity(crate::ActivitySnapshot {
                revision: 42,
                agents: vec![crate::AgentActivity {
                    session,
                    project: crate::ProjectId::from_u128(1),
                    provider: crate::AgentProvider::Claude,
                    state: crate::AgentState::Blocked,
                }],
                events: vec![crate::ActivityEvent {
                    id: 1,
                    session,
                    project: crate::ProjectId::from_u128(1),
                    provider: crate::AgentProvider::Claude,
                    kind: crate::ActivityKind::Attention,
                    read: false,
                    timestamp: 123,
                }],
            }),
        },
        Message::Reply {
            id: RequestId(2),
            body: ReplyBody::ActivityAcknowledged,
        },
        Message::Reply {
            id: RequestId(3),
            body: ReplyBody::ActivityClaimed(vec![1]),
        },
    ]);
    samples
}

fn files_samples() -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(9),
            body: RequestBody::ListFolders(ServerPath(b"/home/dev".to_vec())),
        },
        Message::Reply {
            id: RequestId(9),
            body: ReplyBody::Folders(vec![ServerPath(b"code".to_vec())]),
        },
        Message::Request {
            id: RequestId(10),
            body: RequestBody::Upload(crate::UploadChunk {
                session: SessionId::from(NonZeroU64::MIN),
                upload: crate::OperationId::from_u128(1),
                name: "screenshot.png".into(),
                offset: 0,
                bytes: b"\x89PNG".to_vec(),
                last: true,
            }),
        },
        Message::Reply {
            id: RequestId(10),
            body: ReplyBody::Uploaded(Some(ServerPath(
                b"/home/dev/.local/state/muxy/uploads/1/screenshot.png".to_vec(),
            ))),
        },
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Files(crate::FilesRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::FilesAction::List(ServerPath(Vec::new())),
            }),
        },
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Files(crate::FilesReply::Entries(vec![crate::FileEntry {
                name: ServerPath(b"file".to_vec()),
                path: ServerPath(b"file".to_vec()),
                is_directory: false,
                is_ignored: false,
            }])),
        },
        Message::FilesChanged {
            project: crate::ProjectId::from_u128(1),
            changes: crate::FileChanges {
                paths: vec![ServerPath(b"file".to_vec())],
                rescan: false,
            },
        },
        Message::Request {
            id: RequestId(2),
            body: RequestBody::Files(crate::FilesRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::FilesAction::ReadBytes(ServerPath(b"logo.png".to_vec())),
            }),
        },
        Message::Reply {
            id: RequestId(2),
            body: ReplyBody::Files(crate::FilesReply::Bytes(crate::FileBytes {
                path: ServerPath(b"logo.png".to_vec()),
                bytes: vec![0x89, b'P', b'N', b'G', 0xff],
            })),
        },
        Message::Request {
            id: RequestId(3),
            body: RequestBody::Files(crate::FilesRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::FilesAction::WriteBytes {
                    path: ServerPath(b"logo.png".to_vec()),
                    bytes: vec![0x89, b'P', b'N', b'G', 0xff],
                },
            }),
        },
    ]
}

fn file_chunk_samples() -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(4),
            body: RequestBody::Files(crate::FilesRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::FilesAction::ReadRange {
                    path: ServerPath(b"design.fig".to_vec()),
                    offset: 4,
                    length: 1024,
                },
            }),
        },
        Message::Reply {
            id: RequestId(4),
            body: ReplyBody::Files(crate::FilesReply::Chunk(crate::FileChunk {
                path: ServerPath(b"design.fig".to_vec()),
                size: 8,
                offset: 4,
                bytes: vec![0, 1, 0, 0xff],
            })),
        },
        Message::Request {
            id: RequestId(5),
            body: RequestBody::Files(crate::FilesRequest {
                project: crate::ProjectId::from_u128(1),
                action: crate::FilesAction::WriteChunk {
                    path: ServerPath(b"design.fig".to_vec()),
                    upload: 9,
                    offset: 4,
                    bytes: vec![0, 1, 0, 0xff],
                    commit: true,
                    abort: false,
                },
            }),
        },
    ]
}

fn acknowledged_input_samples() -> Vec<Message> {
    let channel = ChannelId(1);
    vec![
        Message::Request {
            id: RequestId(1),
            body: RequestBody::WriteInput {
                channel,
                bytes: b"pwd\r".to_vec(),
            },
        },
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::InputWritten,
        },
    ]
}

fn exec_samples() -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(90),
            body: RequestBody::Exec(crate::ExecRequest {
                job: 1,
                project: crate::ProjectId::from_u128(1),
                argv: vec!["git".into(), "status".into()],
                shell: None,
                cwd: None,
                env: std::collections::BTreeMap::new(),
                stdin: Vec::new(),
                timeout_ms: 30000,
            }),
        },
        Message::Request {
            id: RequestId(91),
            body: RequestBody::CancelExec(1),
        },
        Message::Reply {
            id: RequestId(90),
            body: ReplyBody::Exec(crate::ExecResult {
                stdout: "output".into(),
                stderr: String::new(),
                exit_code: 0,
                timed_out: false,
                truncated: false,
                cancelled: false,
            }),
        },
        Message::Reply {
            id: RequestId(91),
            body: ReplyBody::ExecCancelled,
        },
    ]
}

fn agent_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    let mut samples = agent_request_samples(session);
    samples.extend(agent_reply_samples(session, channel));
    samples.extend(as_thread_samples(session, channel));
    samples.extend(crate::pull_requests::samples(session));
    samples.extend(hand_off_samples(channel));
    samples.extend(link_samples(session, channel));
    samples.extend(thread_settings_samples(session));
    samples.extend(queue_samples(session));
    samples.extend(question_samples(session, channel));
    samples.push(Message::ThreadRecords(vec![crate::ThreadRecord {
        seq: 45,
        time: 1_796_000_000_900,
        event: crate::ThreadEvent::PlanProposed(crate::ItemText {
            item: "plan1".to_owned(),
            text: "# Plan\n\n1. Add the setting\n2. Show the card\n".to_owned(),
        }),
    }]));
    samples.push(Message::ThreadRecords(vec![crate::ThreadRecord {
        seq: 46,
        time: 1_796_000_001_000,
        event: crate::ThreadEvent::Compacted(crate::CompactedEvent {
            automatic: true,
            tokens_before: 167_000,
        }),
    }]));
    samples.push(Message::ThreadRecords(vec![crate::ThreadRecord {
        seq: 47,
        time: 1_796_000_001_100,
        event: crate::ThreadEvent::UsageLimit(crate::UsageLimitEvent {
            reached: true,
            used_percent: 100,
            resets_at: 1_796_010_000,
        }),
    }]));
    samples.push(Message::ThreadRecords(vec![crate::ThreadRecord {
        seq: 50,
        time: 1_796_000_001_400,
        event: crate::ThreadEvent::Background(sample_background()),
    }]));
    samples.extend(rewind_samples(session));
    samples.extend(image_samples(session));
    samples.extend(import_samples());
    samples.extend(scheduled_task_samples());
    samples
}

fn sample_background() -> crate::BackgroundEvent {
    crate::BackgroundEvent {
        count: 1,
        tasks: vec![crate::BackgroundTask {
            id: "bqpwa0q18".to_owned(),
            kind: crate::ToolKind::Command,
            title: "Run the whole test suite".to_owned(),
        }],
    }
}

fn sample_approval() -> crate::Approval {
    crate::Approval {
        id: "7".to_owned(),
        kind: crate::ToolKind::Command,
        title: "cargo test".to_owned(),
        item: Some("call-1".to_owned()),
        can_allow_for_session: true,
    }
}

fn agent_request_samples(session: SessionId) -> Vec<Message> {
    use crate::{AgentAccess, AgentDecision, AgentProvider, AgentRequest, StartThread};
    let project = crate::ProjectId::from_u128(1);
    let directory = ServerPath(b"/work".to_vec());
    vec![
        Message::Request {
            id: RequestId(1),
            body: RequestBody::Agent(AgentRequest::ListAgents),
        },
        Message::Request {
            id: RequestId(2),
            body: RequestBody::Agent(AgentRequest::Start(StartThread {
                plan: false,
                project,
                operation: crate::OperationId::from_u128(2),
                directory: directory.clone(),
                agent: AgentProvider::Codex,
                model: Some("gpt-5.5".to_owned()),
                access: AgentAccess::Ask,
                resume: None,
                prompt: Some("Fix the failing test".to_owned()),
                link: None,
                effort: None,
                fast: false,
                images: Vec::new(),
                origin: None,
            })),
        },
        Message::Request {
            id: RequestId(3),
            body: RequestBody::Agent(AgentRequest::Open {
                session,
                recent: 100,
                after: Some(4),
            }),
        },
        Message::Request {
            id: RequestId(4),
            body: RequestBody::Agent(AgentRequest::History {
                session,
                before: 10,
                max: 50,
            }),
        },
        Message::Request {
            id: RequestId(5),
            body: RequestBody::Agent(AgentRequest::Prompt {
                session,
                text: "Also update the docs".to_owned(),
                images: vec![crate::PromptImage {
                    media_type: "image/png".to_owned(),
                    data: b"\x89PNG\r\n\x1a\n".to_vec(),
                }],
                steer: true,
            }),
        },
        Message::Request {
            id: RequestId(6),
            body: RequestBody::Agent(AgentRequest::Interrupt(session)),
        },
        Message::Request {
            id: RequestId(7),
            body: RequestBody::Agent(AgentRequest::Answer {
                session,
                approval: "7".to_owned(),
                decision: AgentDecision::AllowForSession,
            }),
        },
        Message::Request {
            id: RequestId(8),
            body: RequestBody::Agent(AgentRequest::OpenInTerminal(session)),
        },
        Message::Request {
            id: RequestId(9),
            body: RequestBody::Agent(AgentRequest::FromTerminal(session)),
        },
    ]
}

/// A subagent call and a tool call that runs inside it.
fn subagent_events() -> Vec<crate::ThreadEvent> {
    use crate::{ThreadEvent, ToolKind, ToolStarted};
    vec![
        ThreadEvent::ToolStarted(ToolStarted {
            item: "call-3".to_owned(),
            kind: ToolKind::Subagent,
            title: "Explore the tests".to_owned(),
            parent: None,
        }),
        ThreadEvent::ToolStarted(ToolStarted {
            item: "call-4".to_owned(),
            kind: ToolKind::Read,
            title: "lib.rs".to_owned(),
            parent: Some("call-3".to_owned()),
        }),
    ]
}

fn thread_records() -> Vec<crate::ThreadRecord> {
    use crate::{
        FileChange, FileChangeKind, FilesChanged, ItemText, ThreadEvent, ThreadRecord,
        ToolFinished, ToolKind, ToolStarted, TurnOutcome, Usage,
    };
    let approval = sample_approval();
    let item = |text: &str| ItemText {
        item: "msg-1".to_owned(),
        text: text.to_owned(),
    };
    let events = vec![
        ThreadEvent::Prompt(crate::PromptEvent {
            text: "Fix the failing test".to_owned(),
            images: vec![crate::ImageEvent {
                item: "prompt-1".to_owned(),
                hash: "ab".repeat(32),
                size: 2048,
                width: 640,
                height: 480,
                thumbnail_size: 512,
            }],
            steer: false,
            from: None,
        }),
        ThreadEvent::Ready(crate::ReadyEvent {
            agent_session: "019a-session".to_owned(),
        }),
        ThreadEvent::TurnStarted(crate::TurnStartedEvent {}),
        ThreadEvent::TextDelta(item("Looking")),
        ThreadEvent::Text(item("Looking at the test.")),
        ThreadEvent::ReasoningDelta(item("The assertion")),
        ThreadEvent::ToolStarted(ToolStarted {
            item: "call-1".to_owned(),
            kind: ToolKind::Command,
            title: "cargo test".to_owned(),
            parent: None,
        }),
        ThreadEvent::ToolOutput(ItemText {
            item: "call-1".to_owned(),
            text: "running 1 test".to_owned(),
        }),
        ThreadEvent::ToolFinished(ToolFinished {
            item: "call-1".to_owned(),
            ok: true,
            output: Some("ok".to_owned()),
        }),
        ThreadEvent::FilesChanged(FilesChanged {
            item: "call-2".to_owned(),
            changes: vec![FileChange {
                path: "/work/src/lib.rs".to_owned(),
                kind: FileChangeKind::Update,
                diff: Some("@@ -1 +1 @@\n-a\n+b\n".to_owned()),
            }],
        }),
        ThreadEvent::TurnDiff(crate::TurnDiffEvent {
            diff: "diff --git a/src/lib.rs b/src/lib.rs".to_owned(),
        }),
        ThreadEvent::ApprovalRequested(approval.clone()),
        ThreadEvent::ApprovalResolved(crate::ApprovalResolvedEvent {
            id: "7".to_owned(),
            decision: Some(crate::AgentDecision::Allow),
        }),
        ThreadEvent::Usage(Usage {
            input_tokens: 1200,
            cached_input_tokens: 800,
            output_tokens: 90,
            context_tokens: 45_000,
            context_window: 200_000,
        }),
        ThreadEvent::Title(crate::TextEvent {
            text: "Fix the failing test".to_owned(),
        }),
        ThreadEvent::Warning(crate::TextEvent {
            text: "Retrying after a rate limit".to_owned(),
        }),
        ThreadEvent::TurnFinished(crate::TurnFinishedEvent {
            outcome: TurnOutcome::Completed,
        }),
        ThreadEvent::TurnFinished(crate::TurnFinishedEvent {
            outcome: TurnOutcome::Interrupted,
        }),
        ThreadEvent::TurnFinished(crate::TurnFinishedEvent {
            outcome: TurnOutcome::Failed(crate::FailedOutcome {
                reason: "The agent exited".to_owned(),
            }),
        }),
        ThreadEvent::Exited(crate::ExitedEvent { code: Some(0) }),
    ];
    let records: Vec<ThreadRecord> = events
        .into_iter()
        .chain(subagent_events())
        .zip(1..)
        .map(|(event, seq)| ThreadRecord {
            seq,
            time: 1_796_000_000_000 + seq,
            event,
        })
        .collect();
    records
}

/// The agents a server offers: one it can start, one it can't.
fn sample_agents() -> Vec<crate::AgentOption> {
    use crate::{AgentOption, AgentProvider};
    vec![
        AgentOption {
            provider: AgentProvider::Claude,
            available: true,
            reason: None,
            models: vec![crate::AgentModel {
                id: "claude-opus-5-5".to_owned(),
                label: "Claude Opus 5.5".to_owned(),
                efforts: ["low", "medium", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec(),
                default_effort: Some("medium".to_owned()),
                fast: true,
            }],
            commands: sample_commands(),
            plan: true,
            history: crate::AgentHistory {
                rewind: true,
                fork: true,
            },
        },
        AgentOption {
            provider: AgentProvider::Zai,
            available: false,
            reason: Some("No Z.ai token is set".to_owned()),
            models: Vec::new(),
            commands: Vec::new(),
            plan: false,
            history: crate::AgentHistory::default(),
        },
    ]
}

fn agent_reply_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    use crate::{
        AgentProvider, AgentReply, AgentState, ThreadInfo, ThreadOpened, ThreadPage, ThreadSummary,
    };
    let project = crate::ProjectId::from_u128(1);
    let directory = ServerPath(b"/work".to_vec());
    let records = thread_records();
    vec![
        Message::Reply {
            id: RequestId(1),
            body: ReplyBody::Agent(AgentReply::Agents(sample_agents())),
        },
        Message::Reply {
            id: RequestId(2),
            body: ReplyBody::Agent(AgentReply::Started(crate::SessionInfo {
                project,
                id: session,
                directory,
            })),
        },
        Message::Reply {
            id: RequestId(3),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: ThreadInfo {
                    provider: AgentProvider::Codex,
                    title: "Fix the failing test".to_owned(),
                    state: AgentState::Blocked,
                    agent_session: Some("019a-session".to_owned()),
                    model: Some("gpt-5.5".to_owned()),
                    pending: vec![sample_approval()],
                    terminal: None,
                    link: None,
                    settings: None,
                    queue: crate::QueueEvent::default(),
                    commands: Vec::new(),
                    origin: None,
                    pending_questions: Vec::new(),
                    background: crate::BackgroundEvent::default(),
                    family: None,
                    held: None,
                },
                records: records[..2].to_vec(),
                more_before: false,
                restart: None,
            }))),
        },
        Message::Reply {
            id: RequestId(4),
            body: ReplyBody::Agent(AgentReply::History(ThreadPage {
                records: records[..1].to_vec(),
                more_before: true,
            })),
        },
        Message::Reply {
            id: RequestId(5),
            body: ReplyBody::Agent(AgentReply::Accepted),
        },
        Message::ThreadRecords(records),
        Message::ThreadClosed("Opened in a terminal".to_owned()),
        Message::Reply {
            id: RequestId(6),
            body: ReplyBody::ProjectSessions(crate::ProjectSessions {
                revision: 2,
                sessions: vec![crate::ProjectSession {
                    info: crate::SessionInfo {
                        id: session,
                        project,
                        directory: ServerPath(b"/work".to_vec()),
                    },
                    status: crate::SessionStatus::Live,
                    owner: None,
                    attached: false,
                    thread: Some(ThreadSummary {
                        provider: AgentProvider::Claude,
                        title: "Fix the failing test".to_owned(),
                    }),
                }],
                next: None,
            }),
        },
    ]
}

/// A thread handed to a terminal, and the records of its hand-offs.
fn hand_off_samples(channel: ChannelId) -> Vec<Message> {
    use crate::{AgentProvider, AgentReply, AgentState, ThreadInfo, ThreadOpened};
    vec![
        Message::Reply {
            id: RequestId(7),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: ThreadInfo {
                    provider: AgentProvider::Claude,
                    title: "Fix the failing test".to_owned(),
                    state: AgentState::Idle,
                    agent_session: Some("019a-session".to_owned()),
                    model: None,
                    pending: Vec::new(),
                    terminal: SessionId::new(9),
                    link: None,
                    settings: None,
                    queue: crate::QueueEvent::default(),
                    commands: Vec::new(),
                    origin: None,
                    pending_questions: Vec::new(),
                    background: crate::BackgroundEvent::default(),
                    family: None,
                    held: None,
                },
                records: Vec::new(),
                more_before: true,
                restart: None,
            }))),
        },
        Message::ThreadRecords(
            [SessionId::new(9), None]
                .into_iter()
                .zip(30..)
                .map(|(terminal, seq)| crate::ThreadRecord {
                    seq,
                    time: 1_796_000_000_000 + seq,
                    event: crate::ThreadEvent::HandedOff(crate::HandedOffEvent { terminal }),
                })
                .collect(),
        ),
    ]
}

fn sample_origin() -> crate::ThreadOrigin {
    crate::ThreadOrigin {
        label: "Nightly dependency check".to_owned(),
        trigger: "schedule".to_owned(),
        url: Some("https://app.diatur.com/settings/automations".to_owned()),
    }
}

fn sample_link() -> crate::ThreadLink {
    crate::ThreadLink {
        label: "ATUR-11".to_owned(),
        title: "Link agent threads to issues".to_owned(),
        url: "https://app.diatur.com/joyodigitama/projects/atur/issues/11".to_owned(),
    }
}

/// A screenshot in a thread: the record that refers to it, and reading its
/// thumbnail.
fn image_samples(session: SessionId) -> Vec<Message> {
    use crate::{AgentReply, AgentRequest, BlobChunk, ImageEvent};
    let hash = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".to_owned();
    vec![
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 50,
            time: 1_796_000_000_050,
            event: crate::ThreadEvent::Image(ImageEvent {
                item: "toolu_01".to_owned(),
                hash: hash.clone(),
                size: 48_213,
                width: 1280,
                height: 800,
                thumbnail_size: 6_120,
            }),
        }]),
        Message::Request {
            id: RequestId(13),
            body: RequestBody::Agent(AgentRequest::Blob {
                session,
                hash,
                thumbnail: true,
                offset: 0,
            }),
        },
        Message::Reply {
            id: RequestId(13),
            body: ReplyBody::Agent(AgentReply::Blob(BlobChunk {
                offset: 0,
                total: 12,
                bytes: b"RIFF\x04\0\0\0WEBP".to_vec(),
            })),
        },
    ]
}

/// Another app's scheduled tasks listed.
fn scheduled_task_samples() -> Vec<Message> {
    use crate::{AgentProvider, AgentReply, AgentRequest, ProjectId, ScheduledTask, SessionId};
    vec![
        Message::Request {
            id: RequestId(18),
            body: RequestBody::Agent(AgentRequest::ListScheduledTasks),
        },
        Message::Reply {
            id: RequestId(18),
            body: ReplyBody::Agent(AgentReply::ScheduledTasks(vec![ScheduledTask {
                source: "4b0f2a52-7d0c-4f39-9d55-0d6c7a1f3b21".to_owned(),
                title: "Weekly dependency check".to_owned(),
                prompt: "Check the dependencies.".to_owned(),
                enabled: true,
                schedule: "fixed_time".to_owned(),
                at: None,
                time: "09:00".to_owned(),
                days: vec![1],
                every_ms: 0,
                timezone: Some("Asia/Jakarta".to_owned()),
                next_run: Some(1_796_000_000_000),
                thread_mode: "continue".to_owned(),
                thread: Some(SessionId::from(NonZeroU64::MIN)),
                workspace: "root".to_owned(),
                driver: "claudeAgent".to_owned(),
                agent: Some(AgentProvider::Claude),
                model: Some("claude-opus-5-5".to_owned()),
                options: vec!["effort=high".to_owned()],
                access: "full-access".to_owned(),
                plan: false,
                gate: false,
                steers: false,
                own_config: None,
                project: "atur".to_owned(),
                atur_project: Some(ProjectId::from_u128(
                    0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
                )),
                unknown: Vec::new(),
                bad_days: false,
                folder: "/home/dev/atur".to_owned(),
                outer: None,
                utc_offset: None,
                base_ref: None,
                from_origin: false,
                home_project: false,
                setup_script: false,
            }])),
        },
    ]
}

/// Another app's conversations listed and one continued as a thread.
fn import_samples() -> Vec<Message> {
    use crate::{
        AgentProvider, AgentReply, AgentRequest, AgentState, ImportSummary, ImportThread,
        ImportableThread, OperationId, ProjectId, ServerPath, SessionId, ThreadListing,
    };
    let source = "9da1a515-ecb2-4f02-98ea-523961ea48a0".to_owned();
    let project = ProjectId::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    vec![
        Message::Request {
            id: RequestId(14),
            body: RequestBody::Agent(AgentRequest::ListImports),
        },
        Message::Reply {
            id: RequestId(14),
            body: ReplyBody::Agent(AgentReply::Imports(vec![ImportableThread {
                source: source.clone(),
                title: "Reframe Atur Terminal as Atur Build".to_owned(),
                project: "atur".to_owned(),
                directory: ServerPath(b"/home/dev/atur".to_vec()),
                agent: AgentProvider::Claude,
                updated: 1_796_000_000_000,
                thread: None,
                running: false,
                archived: false,
                root: ServerPath(b"/home/dev/atur".to_vec()),
            }])),
        },
        Message::Request {
            id: RequestId(15),
            body: RequestBody::Agent(AgentRequest::Import(ImportThread {
                project,
                operation: OperationId::from_u128(0x0fed_cba9_8765_4321_0fed_cba9_8765_4321),
                source,
            })),
        },
        Message::Request {
            id: RequestId(16),
            body: RequestBody::Agent(AgentRequest::ImportAll),
        },
        Message::Reply {
            id: RequestId(16),
            body: ReplyBody::Agent(AgentReply::ImportedAll(ImportSummary {
                projects: 12,
                icons: 3,
                threads: 140,
                running: 2,
                failed: 1,
            })),
        },
        Message::Request {
            id: RequestId(17),
            body: RequestBody::Agent(AgentRequest::ListThreads),
        },
        Message::Reply {
            id: RequestId(17),
            body: ReplyBody::Agent(AgentReply::Threads(vec![
                ThreadListing {
                    session: SessionId::from(NonZeroU64::MIN),
                    project,
                    provider: AgentProvider::Claude,
                    title: "Reframe Atur Terminal as Atur Build".to_owned(),
                    updated: 1_796_000_000_000,
                    state: AgentState::Working,
                    background: 0,
                    parent: None,
                    pull_request: None,
                },
                ThreadListing {
                    session: SessionId::from(NonZeroU64::MAX),
                    project,
                    provider: AgentProvider::Codex,
                    title: "Review Open PR Updates".to_owned(),
                    updated: 0,
                    state: AgentState::Idle,
                    background: 2,
                    parent: None,
                    pull_request: Some(crate::PullRequestBadge {
                        number: 12,
                        state: crate::PullRequestState::Open,
                        checks: Some(crate::CheckState::Failed),
                    }),
                },
            ])),
        },
    ]
}

/// A thread's settings changing: the record that tells open channels and the
/// request that changes them, with plan mode on.
fn thread_settings_samples(session: SessionId) -> Vec<Message> {
    use crate::{AgentAccess, AgentRequest};
    vec![
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 40,
            time: 1_796_000_000_000,
            event: crate::ThreadEvent::Configured(crate::ThreadSettings {
                model: Some("claude-sonnet-5-5".to_owned()),
                effort: Some("high".to_owned()),
                fast: false,
                access: AgentAccess::Full,
                plan: false,
            }),
        }]),
        Message::Request {
            id: RequestId(13),
            body: RequestBody::Agent(AgentRequest::Configure {
                session,
                settings: crate::ThreadSettings {
                    model: Some("claude-sonnet-5-5".to_owned()),
                    effort: Some("high".to_owned()),
                    fast: false,
                    access: AgentAccess::Full,
                    plan: true,
                },
            }),
        },
    ]
}

/// A thread linked to an issue: started with a link, linked and unlinked
/// later, and the records that tell open channels.
fn link_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    use crate::{
        AgentAccess, AgentProvider, AgentReply, AgentRequest, AgentState, StartThread, ThreadInfo,
        ThreadOpened,
    };
    vec![
        Message::Request {
            id: RequestId(10),
            body: RequestBody::Agent(AgentRequest::Start(StartThread {
                plan: false,
                project: crate::ProjectId::from_u128(1),
                operation: crate::OperationId::from_u128(3),
                directory: ServerPath(b"/work".to_vec()),
                agent: AgentProvider::Claude,
                model: None,
                access: AgentAccess::AcceptEdits,
                resume: None,
                prompt: Some("Work on ATUR-11".to_owned()),
                link: Some(sample_link()),
                effort: Some("high".to_owned()),
                fast: true,
                images: Vec::new(),
                origin: Some(Box::new(sample_origin())),
            })),
        },
        Message::Request {
            id: RequestId(11),
            body: RequestBody::Agent(AgentRequest::SetLink {
                session,
                link: Some(sample_link()),
            }),
        },
        Message::Request {
            id: RequestId(12),
            body: RequestBody::Agent(AgentRequest::SetLink {
                session,
                link: None,
            }),
        },
        Message::Reply {
            id: RequestId(10),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: ThreadInfo {
                    provider: AgentProvider::Claude,
                    title: "Link agent threads to issues".to_owned(),
                    state: AgentState::Working,
                    agent_session: Some("019a-session".to_owned()),
                    model: None,
                    pending: Vec::new(),
                    terminal: None,
                    link: Some(sample_link()),
                    settings: Some(crate::ThreadSettings {
                        model: Some("claude-sonnet-5-5".to_owned()),
                        effort: Some("high".to_owned()),
                        fast: false,
                        access: AgentAccess::AcceptEdits,
                        plan: false,
                    }),
                    queue: sample_queue(),
                    commands: sample_commands(),
                    origin: Some(sample_origin()),
                    pending_questions: Vec::new(),
                    background: crate::BackgroundEvent::default(),
                    family: None,
                    held: None,
                },
                records: Vec::new(),
                more_before: false,
                restart: None,
            }))),
        },
        Message::ThreadRecords(
            [Some(sample_link()), None]
                .into_iter()
                .zip(40..)
                .map(|(link, seq)| crate::ThreadRecord {
                    seq,
                    time: 1_796_000_000_000 + seq,
                    event: crate::ThreadEvent::Linked(crate::LinkedEvent { link }),
                })
                .collect(),
        ),
    ]
}

fn sample_queue() -> crate::QueueEvent {
    crate::QueueEvent {
        prompts: vec![crate::QueuedPrompt {
            id: 3,
            text: "Then update the docs".to_owned(),
            images: Vec::new(),
        }],
        paused: false,
    }
}

fn sample_question() -> crate::QuestionRequest {
    crate::QuestionRequest {
        id: "q1".to_owned(),
        item: Some("call-3".to_owned()),
        questions: vec![
            crate::Question {
                header: "Database".to_owned(),
                text: "Which database should the service use?".to_owned(),
                options: vec![
                    crate::QuestionOption {
                        label: "SQLite".to_owned(),
                        description: "One file, no server".to_owned(),
                    },
                    crate::QuestionOption {
                        label: "Postgres".to_owned(),
                        description: "Needs a running server".to_owned(),
                    },
                ],
                multi_select: false,
                allow_text: true,
            },
            crate::Question {
                header: "Extras".to_owned(),
                text: "Which extras do you want?".to_owned(),
                options: vec![crate::QuestionOption {
                    label: "Tests".to_owned(),
                    description: String::new(),
                }],
                multi_select: true,
                allow_text: false,
            },
        ],
    }
}

fn question_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    use crate::{AgentProvider, AgentReply, AgentRequest, AgentState, ThreadInfo, ThreadOpened};
    vec![
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 43,
            time: 1_796_000_000_700,
            event: crate::ThreadEvent::QuestionRequested(sample_question()),
        }]),
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 44,
            time: 1_796_000_000_800,
            event: crate::ThreadEvent::QuestionResolved(crate::QuestionResolvedEvent {
                id: "q1".to_owned(),
                answered: true,
            }),
        }]),
        Message::Request {
            id: RequestId(16),
            body: RequestBody::Agent(AgentRequest::AnswerQuestion {
                session,
                question: "q1".to_owned(),
                answers: Some(vec![
                    crate::QuestionAnswer {
                        selected: vec!["SQLite".to_owned()],
                        text: None,
                    },
                    crate::QuestionAnswer {
                        selected: vec!["Tests".to_owned()],
                        text: Some("and docs".to_owned()),
                    },
                ]),
            }),
        },
        Message::Request {
            id: RequestId(17),
            body: RequestBody::Agent(AgentRequest::AnswerQuestion {
                session,
                question: "q1".to_owned(),
                answers: None,
            }),
        },
        Message::Reply {
            id: RequestId(18),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(ThreadOpened {
                channel,
                info: ThreadInfo {
                    provider: AgentProvider::Claude,
                    title: "Pick a database".to_owned(),
                    state: AgentState::Blocked,
                    agent_session: None,
                    model: None,
                    pending: Vec::new(),
                    terminal: None,
                    link: None,
                    settings: None,
                    queue: crate::QueueEvent::default(),
                    commands: Vec::new(),
                    origin: None,
                    pending_questions: vec![sample_question()],
                    background: sample_background(),
                    family: None,
                    held: None,
                },
                records: Vec::new(),
                more_before: false,
                restart: None,
            }))),
        },
    ]
}

fn queue_samples(session: SessionId) -> Vec<Message> {
    vec![
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 42,
            time: 1_796_000_000_600,
            event: crate::ThreadEvent::Commands(crate::CommandsEvent {
                commands: sample_commands(),
            }),
        }]),
        Message::Request {
            id: RequestId(15),
            body: RequestBody::Agent(crate::AgentRequest::FindFiles {
                session,
                query: "thread".to_owned(),
                limit: 50,
            }),
        },
        Message::Reply {
            id: RequestId(15),
            body: ReplyBody::Agent(crate::AgentReply::Files(vec![
                "crates/muxy-app/src/views/thread.rs".to_owned(),
            ])),
        },
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 41,
            time: 1_796_000_000_500,
            event: crate::ThreadEvent::Queue(sample_queue()),
        }]),
        Message::Request {
            id: RequestId(14),
            body: RequestBody::Agent(crate::AgentRequest::Queued {
                session,
                id: 3,
                action: crate::QueueAction::Edit("Then run the tests".to_owned()),
            }),
        },
        Message::Request {
            id: RequestId(19),
            body: RequestBody::Agent(crate::AgentRequest::SetTitle {
                session,
                title: "Fix the login redirect".to_owned(),
            }),
        },
    ]
}

fn rewind_samples(session: SessionId) -> Vec<Message> {
    vec![
        Message::Request {
            id: RequestId(20),
            body: RequestBody::Agent(crate::AgentRequest::Rewind {
                session,
                prompt: 12,
                restore_files: true,
                text: Some("Use a cookie instead".to_owned()),
            }),
        },
        Message::Request {
            id: RequestId(21),
            body: RequestBody::Agent(crate::AgentRequest::Fork {
                session,
                at_record: 18,
            }),
        },
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 48,
            time: 1_796_000_001_200,
            event: crate::ThreadEvent::Checkpoint(crate::CheckpointEvent {
                prompt: 44,
                files: true,
                rewind: true,
                fork: false,
            }),
        }]),
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 49,
            time: 1_796_000_001_300,
            event: crate::ThreadEvent::Rewound(crate::RewoundEvent {
                to: 44,
                files: true,
                saved: Some("refs/atur/threads/2a/before-revert-3-1796000001300".to_owned()),
                not_restored: vec!["logs".to_owned()],
            }),
        }]),
        Message::Request {
            id: RequestId(22),
            body: RequestBody::Agent(crate::AgentRequest::RestoreFiles {
                session,
                saved: "refs/atur/threads/2a/before-revert-3-1796000001300".to_owned(),
            }),
        },
    ]
}

/// A thread's agent working with other threads through Atur's tools.
#[allow(clippy::too_many_lines, reason = "one sample per call")]
fn as_thread_samples(session: SessionId, channel: ChannelId) -> Vec<Message> {
    use crate::{
        AgentProvider, AgentReply, AgentRequest, AgentState, PromptFrom, PromptOrigin,
        PromptSource, StartFromThread, ThreadCall, ThreadFamily, ThreadOutcome, ThreadRef,
        ThreadReport, ThreadStatus,
    };
    let child = SessionId::from(NonZeroU64::MAX);
    let named = |session: SessionId, title: &str| ThreadRef {
        session,
        title: title.to_owned(),
    };
    let call = |id: u32, call: ThreadCall| Message::Request {
        id: RequestId(id),
        body: RequestBody::Agent(AgentRequest::AsThread {
            thread: session,
            call,
        }),
    };
    vec![
        call(
            30,
            ThreadCall::Start(Box::new(StartFromThread {
                project: Some(crate::ProjectId::from_u128(1)),
                operation: crate::OperationId::from_u128(30),
                prompt: "Fix the flaky test".to_owned(),
                title: Some("Flaky test".to_owned()),
                model: Some("claude-sonnet-5-5".to_owned()),
                effort: Some("high".to_owned()),
                worktree: Some(crate::WorktreeAction::Create {
                    project: crate::ProjectId::from_u128(2),
                    directory: ServerPath(b"/work.flaky-test".to_vec()),
                    branch: "atur-flaky-test".to_owned(),
                    base: Some("HEAD".to_owned()),
                }),
                child: true,
            })),
        ),
        call(
            31,
            ThreadCall::Send {
                to: child,
                text: "Also check the retry".to_owned(),
                steer: true,
            },
        ),
        call(
            32,
            ThreadCall::Stop {
                child,
                cancel: true,
            },
        ),
        call(
            33,
            ThreadCall::Status {
                threads: vec![child],
                take: true,
            },
        ),
        Message::Reply {
            id: RequestId(33),
            body: ReplyBody::Agent(AgentReply::Statuses(vec![ThreadStatus {
                thread: named(child, "Flaky test"),
                state: AgentState::Done,
                background: 0,
                settled: true,
                above: false,
                reports: vec![ThreadReport {
                    outcome: ThreadOutcome::Failed,
                    detail: "Usage limit reached".to_owned(),
                    reply: "The test waits for a port that is taken.".to_owned(),
                }],
            }])),
        },
        Message::ThreadRecords(vec![
            crate::ThreadRecord {
                seq: 50,
                time: 1_796_000_001_400,
                event: crate::ThreadEvent::Delegated(named(child, "Flaky test")),
            },
            crate::ThreadRecord {
                seq: 51,
                time: 1_796_000_001_500,
                event: crate::ThreadEvent::Prompt(crate::PromptEvent {
                    text: "\"Flaky test\" finished.".to_owned(),
                    images: Vec::new(),
                    steer: false,
                    from: Some(PromptFrom {
                        origin: PromptOrigin::Report,
                        threads: vec![PromptSource {
                            session: child,
                            title: "Flaky test".to_owned(),
                            report: 1,
                        }],
                    }),
                }),
            },
        ]),
        Message::ThreadRecords(vec![crate::ThreadRecord {
            seq: 52,
            time: 1_796_000_001_600,
            event: crate::ThreadEvent::Held(crate::HeldEvent {
                held: Some(crate::Held {
                    reason: crate::HeldReason::Turns,
                    waiting: 1,
                }),
            }),
        }]),
        Message::Request {
            id: RequestId(35),
            body: RequestBody::Agent(AgentRequest::GoOn(session)),
        },
        Message::Reply {
            id: RequestId(34),
            body: ReplyBody::Agent(AgentReply::Opened(Box::new(crate::ThreadOpened {
                channel,
                info: crate::ThreadInfo {
                    provider: AgentProvider::Claude,
                    title: "Make the tests pass".to_owned(),
                    state: AgentState::Working,
                    agent_session: None,
                    model: None,
                    pending: Vec::new(),
                    terminal: None,
                    link: None,
                    settings: None,
                    queue: crate::QueueEvent::default(),
                    commands: Vec::new(),
                    origin: None,
                    pending_questions: Vec::new(),
                    background: crate::BackgroundEvent::default(),
                    family: Some(ThreadFamily {
                        parent: Some(named(session, "Release 1.2")),
                        children: vec![named(child, "Flaky test")],
                    }),
                    held: Some(crate::Held {
                        reason: crate::HeldReason::Stopped,
                        waiting: 2,
                    }),
                },
                records: Vec::new(),
                more_before: false,
                restart: None,
            }))),
        },
    ]
}

fn sample_commands() -> Vec<crate::AgentCommand> {
    vec![crate::AgentCommand {
        name: "review".to_owned(),
        description: "Review the current changes".to_owned(),
        hint: "[focus]".to_owned(),
    }]
}
