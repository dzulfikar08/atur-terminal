//! Shared protocol contracts, screen types, framing, and local, TLS, and
//! child-process transports.
//!
//! Client and server runtime policy, persistence, UI, and native terminal
//! execution stay with their owners.

mod agent;
pub use agent::{
    AgentAccess, AgentCommand, AgentDecision, AgentHistory, AgentModel, AgentOption, AgentReply,
    AgentRequest, Approval, ApprovalResolvedEvent, BackgroundEvent, BackgroundTask, BlobChunk,
    CheckpointEvent, CommandsEvent, CompactedEvent, ExitedEvent, FailedOutcome, FileChange,
    FileChangeKind, FilesChanged, HandedOffEvent, ImageEvent, ImportSummary, ImportThread,
    ImportableThread, ItemText, LinkedEvent, MAX_AGENT_COMMANDS, MAX_AGENT_MODELS, MAX_AGENT_NAME,
    MAX_AGENTS, MAX_BACKGROUND_TASKS, MAX_BLOB_CHUNK, MAX_COMMAND_TEXT, MAX_EVENT_TEXT,
    MAX_FILE_QUERY, MAX_FOUND_FILES, MAX_IMPORTS, MAX_LINK_LABEL, MAX_LINK_TITLE, MAX_LINK_URL,
    MAX_LISTED_THREADS, MAX_MODEL_EFFORTS, MAX_NOT_RESTORED, MAX_ORIGIN_LABEL, MAX_PROMPT,
    MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, MAX_QUESTION_OPTIONS, MAX_QUESTION_TEXT,
    MAX_QUESTIONS, MAX_QUEUED_PROMPTS, MAX_THREAD_RECORDS, MAX_THREAD_TITLE, ORIGIN_TRIGGERS,
    PROMPT_IMAGE_TYPES, PromptEvent, PromptImage, Question, QuestionAnswer, QuestionOption,
    QuestionRequest, QuestionResolvedEvent, QueueAction, QueueEvent, QueuedPrompt, ReadyEvent,
    RewoundEvent, SAVED_FILES_PREFIX, StartThread, TextEvent, ThreadEvent, ThreadInfo, ThreadLink,
    ThreadListing, ThreadOpened, ThreadOrigin, ThreadPage, ThreadRecord, ThreadSettings,
    ThreadSummary, ToolFinished, ToolKind, ToolStarted, TurnDiffEvent, TurnFinishedEvent,
    TurnOutcome, TurnStartedEvent, Usage, UsageLimitEvent, is_agent_argument, is_blob_hash,
    is_invisible_format, sniff_image_type, truncate_event_text, validate_answers,
    validate_background, validate_commands, validate_prompt_images, validate_queue,
    validate_records,
};
mod agent_tools;
mod pull_requests;
mod scheduled_tasks;
pub use agent_tools::{
    AGENT_TOOLS_ALLOWED, AGENT_TOOLS_ASKED, AGENT_TOOLS_SERVER, AGENT_TOOLS_SOCKET_VARIABLE,
    AGENT_TOOLS_THREAD_VARIABLE, Held, HeldEvent, HeldReason, MAX_REPORT_TEXT, MAX_STATUS_THREADS,
    MAX_THREAD_DEPTH, MAX_TURNS_FROM_REPORTS, MAX_TURNS_FROM_THREADS, MAX_WORKING_BELOW,
    PromptFrom, PromptOrigin, PromptSource, StartFromThread, ThreadCall, ThreadFamily,
    ThreadOutcome, ThreadRef, ThreadReport, ThreadStatus,
};
pub use pull_requests::{
    CheckState, LinkedPullRequest, MAX_PULL_REQUEST_BODY, MAX_PULL_REQUEST_CHECKS,
    MAX_PULL_REQUEST_REPLY, MAX_PULL_REQUEST_TEXT, MAX_THREAD_PULL_REQUESTS, PullRequestBadge,
    PullRequestCall, PullRequestCheck, PullRequestCreate, PullRequestMerge, PullRequestProblem,
    PullRequestRef, PullRequestSource, PullRequestState, PullRequestStatus, PullRequestUpdate,
    PullRequestsEvent, ReviewDecision, ThreadPullRequest, ThreadPullRequests, is_commit,
    is_repository,
};
pub use scheduled_tasks::{MAX_SCHEDULED_PROMPT, MAX_SCHEDULED_TASKS, ScheduledTask};
mod build;
pub use build::{BuildInfo, COMPATIBILITY, ServerInfo};
mod control;
mod exec;
pub use exec::{ExecRequest, ExecResult, MAX_EXEC_OUTPUT};
mod ids;
mod input;
pub use input::{KeyAction, KeyEvent, KeyModifiers, TerminalInput};
mod message;
mod path;
mod samples;
mod screen;
mod session;
mod validate;
mod version;

pub use control::{
    ErrorCode, ErrorReply, ReplyBody, RequestBody, ServerSettingsDoc, TerminalColors,
};
pub use ids::{CONTROL, ChannelId, RequestId, SessionId};
pub use message::{ChannelKind, Message, Topic};
pub use path::ServerPath;
pub use screen::{
    Color, Cursor, CursorShape, Modes, Row, Run, ScreenFrame, Size, Style, Underline,
};
pub use session::{
    AttachSnapshot, ClientKind, ExitReason, ForegroundProcess, HistoryCursor, HistoryPage,
    InputModes, LinkRow, LinkSpan, MetadataEvent, Modifiers, MouseAction, MouseButton, MouseEvent,
    ProgressState, SavedScreen, ScrollDirection, SearchMatch, SearchPage, SearchSource,
    SessionClient, SessionInfo, SessionMetadata, SessionProgress, TerminalProgress,
};
pub use validate::{
    MAX_CLIPBOARD_TEXT, MAX_COLS, MAX_INPUT, MAX_LINK_SPANS, MAX_LINK_URI, MAX_ROWS,
    MAX_SCREEN_CHUNK, MAX_SCREEN_REASON, validate_input, validate_path, validate_search,
    validate_size, validate_versions,
};
pub use version::{CURRENT, FEATURES, Feature, SUPPORTED, V1, V2, Version};

mod graphics;
pub use graphics::{
    CellSize, GraphicImage, GraphicPlacement, Graphics, MAX_GRAPHICS_BYTES, MAX_GRAPHICS_PLACEMENTS,
};

mod project;
pub use project::{
    CATALOG_PAGE_SIZE, CatalogPage, ClientId, DeviceId, MAX_PROJECT_LOGO_BYTES, MAX_PROJECTS,
    OperationId, PROJECT_COLORS, ProjectDescriptor, ProjectId, ProjectIntent, ProjectKind,
    ProjectMutation, ProjectPatch, ProjectSession, ProjectSessions, ServerIdentity, SessionStatus,
    is_project_symbol,
};

mod remote;
pub use remote::{
    DEFAULT_REMOTE_PORT, DeviceCredential, ListenerStatus, MAX_DEVICE_NAME, MAX_DEVICES,
    MAX_PAIRING_HOSTS, PairRequest, Paired, PairedDevice, PairingInvite, PairingOffer,
    RemoteAccessSettings, RemoteAccessState, ServerAddresses, UdpOffer, validate_device_name,
    validate_pairing_hosts,
};

pub mod wire;

pub mod transport;

mod git;
pub use git::{
    GitAction, GitBaseSwitch, GitBranch, GitChangesPreview, GitChecks, GitCommit, GitDiff,
    GitDiffKind, GitDiffRequest, GitDiffRow, GitFile, GitFileStatus, GitLineStat, GitMergeMethod,
    GitPreviewFile, GitPullRequest, GitPullRequestAction, GitPullRequestFilter, GitPushDestination,
    GitRawDiff, GitRef, GitRefKind, GitReply, GitRepoInfo, GitRequest, GitStatus, GitSummary,
    GitUpstreamStat, GitWorktree, WorktreeAction, WorktreeHook, WorktreeIntent, WorktreeOptions,
    WorktreeRemoval,
};

mod activity;
pub use activity::{
    ACTIVITY_HISTORY_LIMIT, ActivityEvent, ActivityKind, ActivitySnapshot, AgentActivity,
    AgentProvider, AgentState,
};

mod files;
pub use files::{
    FileBytes, FileChanges, FileChunk, FileContent, FileEntry, FileInfo, FilesAction, FilesReply,
    FilesRequest, MAX_CHUNKED_FILE_BYTES, MAX_FILE_BYTES, MAX_FILE_CHANGES, MAX_FILE_ENTRIES,
    MAX_FILE_PATH_BYTES, validate_folder_names, validate_folder_path,
};

mod upload;
pub use upload::{
    MAX_UPLOAD_BYTES, MAX_UPLOAD_CHUNK, MAX_UPLOAD_NAME, UploadChunk, validate_uploaded,
};
