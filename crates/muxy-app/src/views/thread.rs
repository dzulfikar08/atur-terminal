//! An agent thread's pane: the conversation, the approvals the agent waits
//! for, and a composer. A new pane is a draft until its first prompt starts
//! the thread.

mod attachments;
mod background;
mod completion;
mod diff;
mod diff_panel;
mod draft;
mod draft_actions;
mod family;
mod find;
mod header;
mod highlight;
mod inline;
mod markdown;
mod message;
mod meter;
mod plan;
mod pull_requests;
mod question;
mod queue;
mod quotes;
mod rewind;
mod rich;
mod settings;
pub(crate) mod transcript;

pub(crate) use draft::{Carry, Changes, DraftPlace, RepoState, WorktreePlan};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ListAlignment, ListState, MouseButton, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, StyledImage as _, Subscription, Task, Window,
    actions, div, prelude::FluentBuilder, px, relative, svg,
};
use muxy_app_core::settings::ThreadReadingSettings;
use muxy_app_core::{ProjectId, ServerId, ThreadPane};
use muxy_client::{Client, ThreadLink, ThreadStreamEvent};
use muxy_protocol::{
    AgentDecision, AgentProvider, AgentState, Approval, FileChangeKind, OperationId, ServerPath,
    SessionId, SessionInfo, StartThread, ThreadInfo, ThreadOpened, ThreadRecord, ToolKind,
};
use muxy_ui::components::ButtonInteraction;
use muxy_ui::icon::Icon;
use muxy_ui::selectable_text::{Selection, Selector};
use muxy_ui::text_input::{InputStyle, TextInput};
use muxy_ui::theme::{Metrics, Theme};
use muxy_ui::{components::IconGlyph, tr};

use transcript::{Answer, DiffLine, Entry, Holder, Reply, Tone, Transcript};

actions!(
    thread,
    [
        Send,
        Newline,
        Steer,
        CompletionNext,
        CompletionPrevious,
        CompletionAccept,
        CompletionDismiss,
        CopySelection,
        ClearSelection,
        OpenFind,
        FindPrevious,
        ToggleDiffPanel,
        IncreaseTextSize,
        DecreaseTextSize,
        ResetTextSize
    ]
);

/// Records an opened thread shows at first; older ones load on request.
const RECENT: u16 = 200;
const HISTORY_PAGE: u16 = 200;
/// The most lines one entry draws; the rest is summarized.
const MAX_LINES: usize = 600;
/// Lines of tool output shown before it is expanded.
const PREVIEW_LINES: usize = 6;
/// The widest an image is drawn: thumbnails at most their own 480 pixels,
/// opened images at most this.
const THUMBNAIL_SIDE: f32 = 480.0;
const IMAGE_WIDTH: f32 = 720.0;

/// An image of the thread, as read from the server.
enum Picture {
    Loading,
    Ready(Arc<gpui::Image>),
    Failed,
}

pub(crate) enum ThreadViewEvent {
    /// The first prompt started the thread.
    Started(SessionId),
    /// The thread was handed to this terminal session, which the app opens.
    OpenedInTerminal(SessionInfo),
    /// The user clicked the thread's link: an `https://` URL for the
    /// system's browser.
    OpenLink(String),
    Focus,
    /// The reader changed the text size with the keys; the app saves it for
    /// every thread.
    Reading(ThreadReadingSettings),
    /// The model menu opened: the server's agents are listed again, as an
    /// agent may have listed its models since.
    ModelsWanted,
    /// The new-thread card's reveal button: the thread's folder in the file
    /// manager.
    RevealFolder,
    /// A file a reply links to, or the diff panel's Open in editor, at the
    /// line named or of its first change. The agent wrote the path, so it is
    /// only ever shown, never run.
    OpenFile {
        path: std::path::PathBuf,
        line: Option<u32>,
    },
    /// The new-thread card's Open in: the thread's folder in the editor or
    /// file manager that has this ID.
    OpenIn(String),
    /// A new thread's "start without a project": its pane moves to its
    /// computer's Home project.
    StartWithoutProject,
    /// The screen changed the project's repository (a branch, a commit, a
    /// push) or made a worktree, so the app reads Git and the catalog again.
    GitChanged,
    /// A turn ended, so the agent may have changed files: the app reads the
    /// summary and the changes again, and what never changes in a turn only
    /// when it was not read yet.
    TurnFinished,
    /// The thread started in this folder instead of its project's own, a
    /// worktree the screen made, which the pane keeps across restarts.
    Relocated(std::path::PathBuf),
    /// A fork of this thread started: the app shows the new thread.
    Forked(SessionInfo),
    /// A chip or menu named another thread of this computer: the app shows
    /// it.
    ShowThread(SessionId),
}

/// What the origin chip says on hover: how the automation was triggered.
fn origin_tooltip(trigger: &str) -> SharedString {
    match trigger {
        "schedule" => tr!("Started by a schedule"),
        "webhook" => tr!("Started by a webhook"),
        "issue" => tr!("Started by an issue"),
        _ => tr!("Started by hand with Run now"),
    }
}

/// The keys of a thread's message box; registered after the text input's
/// own, so these win there.
pub(crate) fn register_shortcuts(registry: &mut muxy_ui::shortcuts::Registry<'_>) {
    use muxy_core::shortcuts::ShortcutId;
    registry.register(ShortcutId::ThreadSend, &Send);
    registry.register(ShortcutId::ThreadNewline, &Newline);
    registry.register(ShortcutId::ThreadSteer, &Steer);
    registry.register(ShortcutId::ThreadCompletionNext, &CompletionNext);
    registry.register(ShortcutId::ThreadCompletionPrevious, &CompletionPrevious);
    registry.register(ShortcutId::ThreadCompletionAccept, &CompletionAccept);
    registry.register(ShortcutId::ThreadCompletionDismiss, &CompletionDismiss);
    registry.register(ShortcutId::ThreadCopySelection, &CopySelection);
    registry.register(ShortcutId::ThreadClearSelection, &ClearSelection);
    registry.register(ShortcutId::ThreadFind, &OpenFind);
    registry.register(ShortcutId::ThreadFindPrevious, &FindPrevious);
    registry.register(ShortcutId::ThreadToggleDiffPanel, &ToggleDiffPanel);
    registry.register(ShortcutId::ThreadIncreaseTextSize, &IncreaseTextSize);
    registry.register(ShortcutId::ThreadDecreaseTextSize, &DecreaseTextSize);
    registry.register(ShortcutId::ThreadResetTextSize, &ResetTextSize);
}

/// Where a thread runs, as the app's sidebar knows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Place {
    pub(crate) project: String,
    /// The folder, with the home folder as `~`.
    pub(crate) folder: String,
    pub(crate) branch: Option<String>,
    /// The computer the folder is on, as the app names it.
    pub(crate) machine: String,
    /// The folder is on this computer.
    pub(crate) local: bool,
    /// The folder's uncommitted changes, when Git has listed them.
    pub(crate) changes: Option<Changes>,
    /// The project whose repository the thread's branch, changes and Git
    /// actions are about: the worktree's own project for a thread that
    /// started in a worktree. `None` until the app told; then the pane's.
    pub(crate) git_project: Option<ProjectId>,
    /// What the screen offers beyond the above, from the repository: its
    /// branches, the editors to open it in. `None` until the app told.
    pub(crate) draft: Option<DraftPlace>,
}

enum Phase {
    /// No thread yet: the first prompt starts one.
    Draft,
    Connecting,
    Open,
    /// The thread's channel closed; why, when the server said.
    Closed(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Sending,
    /// Handing the thread to a terminal, or taking it back.
    Switching,
}

enum Incoming {
    Opened(Result<(Box<ThreadOpened>, Arc<ThreadLink>), String>),
    Stream(ThreadStreamEvent),
}

pub(crate) struct ThreadView {
    pub(crate) server: ServerId,
    project: ProjectId,
    directory: ServerPath,
    /// The thread's folder on this computer, which diff paths are in.
    root: std::path::PathBuf,
    /// The files the plans of the transcript were saved to, by the plan's
    /// item ID: entry numbers move when older records load.
    saved_plans: HashMap<String, String>,
    pub(crate) config: ThreadPane,
    client: Option<Client>,
    phase: Phase,
    records: Vec<ThreadRecord>,
    transcript: Transcript,
    info: Option<ThreadInfo>,
    more_before: bool,
    loading_older: bool,
    list: ListState,
    input: Entity<TextInput>,
    /// Images to send with the next prompt.
    attachments: Vec<attachments::Attachment>,
    /// Images being read or made smaller for sending.
    preparing: usize,
    /// Parts of the agent's replies to send as quotes with the next prompt.
    quotes: Vec<quotes::Quote>,
    /// The ID of the next quote.
    next_quote: u64,
    /// The find bar of the transcript, while it is open.
    thread_find: Option<find::FindBar>,
    /// While an entry is drawn: its number and how many matches of the find
    /// the drawing has met in it. `None` for entries the find skips.
    find_seen: Cell<Option<(usize, usize)>>,
    /// The message whose Copy button says Copied for a moment.
    copied: Option<usize>,
    copied_reset: Option<Task<()>>,
    /// The quotes the send under way carries.
    sending_quotes: Vec<u64>,
    /// The answers being given to the question the agent waits for.
    question: Option<question::QuestionForm>,
    /// The text selected in the transcript.
    selection: Selection,
    /// The parsed Markdown of the replies and plans drawn so far.
    documents: RefCell<HashMap<usize, markdown::Document>>,
    /// Takes focus when the transcript text is pressed, so Copy reaches it.
    reading: FocusHandle,
    /// The queued prompt whose text the message box edits; sending saves it.
    editing: Option<u64>,
    /// Going back to before an earlier prompt, which the user began.
    rewinding: Option<rewind::Rewinding>,
    /// The open list of `/` or `@` completions.
    completion: Option<completion::Completion>,
    /// Counts file searches, so only the latest one's answer shows.
    finding: u64,
    /// The agent's commands outside any project, from the server's agents.
    agent_commands: Vec<muxy_protocol::AgentCommand>,
    /// The ID of the next attachment.
    next_attachment: u64,
    /// The attachments the send under way carries.
    sending_attachments: Vec<u64>,
    /// The models the agent offers, its default first.
    models: Vec<muxy_protocol::AgentModel>,
    /// What the agent's plan mode offers.
    plan_mode: plan::State,
    /// The settings menu that is open under the composer.
    menu: Option<settings::Menu>,
    /// Settings sent to the server, until the thread's records confirm them.
    requested: Option<muxy_protocol::ThreadSettings>,
    /// The diff panel beside the conversation.
    diff_panel: diff_panel::DiffPanel,
    /// The thread's pull requests, for the header.
    pulls: pull_requests::Pulls,
    /// The new-thread screen's project card.
    project_card: draft::ProjectCard,
    /// The choices of the new-thread screen (checkout, branch, commit), also
    /// the menus and the commit form of a started thread's header.
    draft: draft_actions::Draft,
    /// The title of the thread while its header edits it.
    renaming: Option<header::Rename>,
    /// Entries shown in full: tool output, reasoning, diffs, images.
    expanded: HashSet<usize>,
    /// Replies shown past their first step of lines, by entry: how many more
    /// steps were asked for.
    unfolded: HashMap<usize, usize>,
    /// The work runs unfolded, by their first entry.
    open_works: HashSet<usize>,
    /// Images read so far, by hash and whether it is the thumbnail. Filled
    /// while drawing, which first asks the server.
    pictures: RefCell<HashMap<(String, bool), Picture>>,
    /// A request of this pane on its way, which the buttons wait for.
    busy: Option<Busy>,
    error: Option<String>,
    link: Option<Arc<ThreadLink>>,
    /// The link of an open in progress, so closing the view closes it even
    /// before its reply arrives.
    opening_link: Arc<Mutex<Option<Arc<ThreadLink>>>>,
    stream: Option<Task<()>>,
    /// Starting is idempotent per operation: asking again after a timeout
    /// gets the thread the first request started.
    start_operation: OperationId,
    /// Counts opens, so a replaced stream's messages are ignored.
    opening: u64,
    theme: Theme,
    metrics: Metrics,
    /// How the transcript and message box read: text size, line spacing,
    /// column width.
    look: ThreadReadingSettings,
    /// The project and folder the thread runs in.
    place: Option<Place>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThreadViewEvent> for ThreadView {}

impl Focusable for ThreadView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ThreadView {
    #[allow(clippy::too_many_lines, reason = "Every field, set once")]
    pub(crate) fn new(
        server: ServerId,
        project: ProjectId,
        directory: &std::path::Path,
        config: ThreadPane,
        theme: Theme,
        metrics: Metrics,
        cx: &mut Context<Self>,
    ) -> Self {
        let owner = cx.weak_entity();
        let look = ThreadReadingSettings::default();
        let input = cx.new(|cx| {
            TextInput::new(input_style(&theme, metrics, &look), cx)
                .multiline()
                .with_placeholder_key(muxy_ui::l10n::tr_key!(
                    "Ask the agent… (Enter sends, Shift+Enter adds a line)"
                ))
                // A pasted image or image file is attached; text pastes as text.
                .with_paste_delegate(move |_, cx| {
                    let content = muxy_ui::pasteboard::read_content(cx);
                    owner
                        .update(cx, |view: &mut Self, cx| match content {
                            Ok(muxy_ui::pasteboard::Content::Image(bytes)) => {
                                view.attach_images(vec![bytes], cx);
                                true
                            }
                            Ok(muxy_ui::pasteboard::Content::Files(paths)) => {
                                view.attach_files(paths, cx)
                            }
                            Ok(muxy_ui::pasteboard::Content::Text) => false,
                            Err(error) => {
                                view.error = Some(error);
                                cx.notify();
                                true
                            }
                        })
                        .unwrap_or(false)
                })
        });
        let completions = cx.subscribe(&input, |view: &mut Self, _, event, cx| {
            if matches!(event, muxy_ui::text_input::InputEvent::Changed) {
                view.update_completion(cx);
            }
        });
        let phase = if config.session.is_some() {
            Phase::Connecting
        } else {
            Phase::Draft
        };
        Self {
            server,
            project,
            directory: ServerPath(directory.as_os_str().as_encoded_bytes().to_vec()),
            root: directory.to_path_buf(),
            saved_plans: HashMap::new(),
            plan_mode: plan::State::default(),
            config,
            client: None,
            phase,
            records: Vec::new(),
            transcript: Transcript::default(),
            info: None,
            more_before: false,
            loading_older: false,
            list: ListState::new(0, ListAlignment::Bottom, px(600.0)),
            input,
            attachments: Vec::new(),
            question: None,
            quotes: Vec::new(),
            next_quote: 0,
            thread_find: None,
            find_seen: Cell::new(None),
            copied: None,
            copied_reset: None,
            sending_quotes: Vec::new(),
            selection: Selection::default(),
            documents: RefCell::default(),
            reading: cx.focus_handle(),
            preparing: 0,
            editing: None,
            rewinding: None,
            completion: None,
            finding: 0,
            agent_commands: Vec::new(),
            next_attachment: 0,
            sending_attachments: Vec::new(),
            models: Vec::new(),
            menu: None,
            requested: None,
            diff_panel: diff_panel::DiffPanel::default(),
            pulls: pull_requests::Pulls::default(),
            project_card: draft::ProjectCard::default(),
            draft: draft_actions::Draft::default(),
            renaming: None,
            expanded: HashSet::new(),
            unfolded: HashMap::new(),
            open_works: HashSet::new(),
            pictures: RefCell::default(),
            busy: None,
            error: None,
            link: None,
            opening_link: Arc::default(),
            stream: None,
            start_operation: OperationId::new(),
            opening: 0,
            theme,
            metrics,
            look: ThreadReadingSettings::default(),
            place: None,
            focus: cx.focus_handle(),
            _subscriptions: vec![completions],
        }
    }

    pub(crate) fn project(&self) -> ProjectId {
        self.project
    }

    /// Where the thread runs, once the app told it.
    #[cfg(test)]
    pub(crate) fn place(&self) -> Option<&Place> {
        self.place.as_ref()
    }

    /// How the thread reads now.
    #[cfg(test)]
    pub(crate) fn look(&self) -> &ThreadReadingSettings {
        &self.look
    }

    /// The folder the thread runs in.
    pub(crate) fn directory(&self) -> &std::path::Path {
        &self.root
    }

    /// The text field that takes focus when the pane does.
    pub(crate) fn input_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    /// Follows the app's theme; nothing happens when it is the same.
    pub(crate) fn set_theme(&mut self, theme: &Theme, metrics: Metrics, cx: &mut Context<Self>) {
        if same_theme(&self.theme, theme) && self.metrics.scaled(1.0) == metrics.scaled(1.0) {
            return;
        }
        let resized = self.metrics.scaled(1.0) != metrics.scaled(1.0);
        self.theme = theme.clone();
        self.metrics = metrics;
        if resized {
            self.remeasure_rows();
        }
        self.restyle_input(cx);
        cx.notify();
    }

    /// Follows the reading settings; nothing happens when they are the same.
    pub(crate) fn set_look(&mut self, look: &ThreadReadingSettings, cx: &mut Context<Self>) {
        if self.look == *look {
            return;
        }
        self.look = look.clone();
        self.remeasure_rows();
        self.restyle_input(cx);
        cx.notify();
    }

    /// Measures the rows again, as the text size changed, where the reader
    /// was: `reset` alone drops a bottom-aligned list to its end.
    fn remeasure_rows(&self) {
        let top = self.list.logical_scroll_top();
        self.list.reset(self.transcript.entries().len());
        self.list.scroll_to(top);
    }

    /// Tells the thread where it runs; nothing happens when it is the same.
    pub(crate) fn set_place(&mut self, place: Option<Place>, cx: &mut Context<Self>) {
        if self.place != place {
            self.place = place;
            cx.notify();
        }
    }

    fn restyle_input(&self, cx: &mut Context<Self>) {
        let style = input_style(&self.theme, self.metrics, &self.look);
        self.input
            .update(cx, |input, cx| input.set_style(style, cx));
        if let Some(bar) = &self.thread_find {
            let style = InputStyle::compact(&self.theme, &self.metrics);
            bar.input.update(cx, |input, cx| input.set_style(style, cx));
        }
    }

    /// The text size moved by `delta` points, or back to the default when
    /// `delta` is `None`, which the app saves for every thread.
    pub(crate) fn zoom_text(&mut self, delta: Option<f32>, cx: &mut Context<Self>) {
        let look = match delta {
            Some(delta) => self.look.zoomed(delta),
            None => ThreadReadingSettings {
                font_size: ThreadReadingSettings::DEFAULT_FONT_SIZE,
                ..self.look.clone()
            },
        };
        if look != self.look {
            self.set_look(&look, cx);
            cx.emit(ThreadViewEvent::Reading(look));
        }
    }

    /// `base` points of a text size the way the old 12-point body drew it,
    /// scaled with the reading text size.
    fn rel(&self, base: f32) -> gpui::Pixels {
        self.metrics.scaled(base * self.look.font_size / 12.0)
    }

    /// The server's connection for threads, or `None` while it is gone (with
    /// why, when connecting failed). Opens the thread when one arrives.
    pub(crate) fn set_client(
        &mut self,
        client: Option<Client>,
        failure: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if client.is_none()
            && let Some(failure) = failure
            && matches!(self.phase, Phase::Connecting)
        {
            self.phase = Phase::Failed(failure);
            cx.notify();
        }
        let changed = match (&self.client, &client) {
            (Some(old), Some(new)) => !old.same_connection(new),
            (None, None) => false,
            _ => true,
        };
        if !changed {
            return;
        }
        self.client = client;
        if self.client.is_some() {
            if self.config.session.is_some() && !matches!(self.phase, Phase::Open) {
                self.open(cx);
            }
        } else if self.config.session.is_some() {
            self.close_stream();
            self.phase = Phase::Closed(tr!("Reconnecting to the server…").to_string());
        }
        cx.notify();
    }

    /// Ends the thread's channel, and the thread that reads it.
    fn close_stream(&mut self) {
        self.opening += 1;
        self.stream = None;
        if let Some(link) = self.link.take() {
            link.close();
        }
        let opening = self
            .opening_link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(link) = opening {
            link.close();
        }
    }

    /// Opens the thread's channel, catching up from the last record shown.
    fn open(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        self.close_stream();
        let opening = self.opening;
        self.phase = Phase::Connecting;
        let after = (!self.records.is_empty()).then(|| self.transcript.last_seq());
        let (sender, receiver) = async_channel::unbounded::<Incoming>();
        let slot: Arc<Mutex<Option<Arc<ThreadLink>>>> = Arc::default();
        self.opening_link = Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name("thread-stream".into())
            .spawn(move || match client.open_thread(session, RECENT, after) {
                Ok((opened, link)) => {
                    let link = Arc::new(link);
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&link));
                    let sent = sender
                        .send_blocking(Incoming::Opened(Ok((Box::new(opened), Arc::clone(&link)))));
                    if sent.is_err() {
                        // The view is gone or opened again.
                        link.close();
                        return;
                    }
                    while let Some(event) = link.recv() {
                        let ends = matches!(event, ThreadStreamEvent::Closed(_));
                        if sender.send_blocking(Incoming::Stream(event)).is_err() || ends {
                            break;
                        }
                    }
                }
                Err(error) => {
                    let _ = sender.send_blocking(Incoming::Opened(Err(error.to_string())));
                }
            });
        if let Err(error) = spawned {
            self.phase = Phase::Failed(error.to_string());
            return;
        }
        self.stream = Some(cx.spawn(async move |this, cx| {
            while let Ok(incoming) = receiver.recv().await {
                if this
                    .update(cx, |view, cx| view.receive(opening, incoming, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn receive(&mut self, opening: u64, incoming: Incoming, cx: &mut Context<Self>) {
        if opening != self.opening {
            if let Incoming::Opened(Ok((_, link))) = incoming {
                link.close();
            }
            return;
        }
        match incoming {
            Incoming::Opened(Ok((opened, link))) => {
                if let Some(last) = self.opened(*opened) {
                    link.ack(last);
                }
                self.opening_link
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                self.link = Some(link);
                self.ask_pull_requests(false, cx);
            }
            Incoming::Opened(Err(error)) => self.phase = Phase::Failed(error),
            Incoming::Stream(ThreadStreamEvent::Records(records)) => {
                // The agent may have changed files: the header's branch and
                // changes are read again.
                let finished = records.iter().any(|record| {
                    matches!(record.event, muxy_protocol::ThreadEvent::TurnFinished(_))
                });
                if finished {
                    cx.emit(ThreadViewEvent::TurnFinished);
                }
                // The agent may have opened or pushed a pull request.
                let linked = records.iter().any(|record| {
                    matches!(record.event, muxy_protocol::ThreadEvent::PullRequests(_))
                });
                if linked || finished {
                    self.pull_requests_changed(linked, cx);
                }
                if let Some(last) = self.take_records(records)
                    && let Some(link) = &self.link
                {
                    link.ack(last);
                }
            }
            Incoming::Stream(ThreadStreamEvent::Closed(reason)) => {
                self.link = None;
                self.stream = None;
                self.phase = Phase::Closed(reason);
            }
        }
        cx.notify();
    }

    /// Takes an `Opened` reply: the latest records, or those after the last
    /// one shown. Returns the record number to acknowledge.
    fn opened(&mut self, opened: ThreadOpened) -> Option<u64> {
        let caught_up = !self.records.is_empty();
        // Images that failed to load get another try on the new connection.
        self.pictures
            .borrow_mut()
            .retain(|_, picture| !matches!(picture, Picture::Failed));
        match opened.restart {
            Some(from) => self.records.retain(|record| record.seq < from),
            None if !caught_up => self.records.clear(),
            None => {}
        }
        if !caught_up || opened.restart.is_some() {
            self.more_before = opened.more_before;
        }
        let known = self.records.last().map_or(0, |record| record.seq);
        self.records.extend(
            opened
                .records
                .into_iter()
                .filter(|record| record.seq > known),
        );
        self.phase = Phase::Open;
        self.config.agent = opened.info.provider;
        let pending = opened.info.pending.clone();
        let questions = opened.info.pending_questions.clone();
        self.info = Some(opened.info);
        self.rebuild(pending, questions);
        // A plain catch-up keeps the entries, and so what was expanded.
        if !caught_up || opened.restart.is_some() {
            self.expanded.clear();
            self.unfolded.clear();
            self.open_works.clear();
        }
        self.records.last().map(|record| record.seq)
    }

    /// Takes records that followed on the channel. Returns the record number
    /// to acknowledge.
    fn take_records(&mut self, mut records: Vec<ThreadRecord>) -> Option<u64> {
        let last = records.last().map(|record| record.seq)?;
        let known = self.transcript.last_seq();
        records.retain(|record| record.seq > known);
        if records
            .iter()
            .any(|record| matches!(record.event, muxy_protocol::ThreadEvent::Rewound(_)))
        {
            // A rewind takes records out of the conversation: what was built
            // from them goes too.
            self.records.extend(records);
            let pending = self.transcript.pending().to_vec();
            let questions = self.transcript.pending_questions().to_vec();
            self.rebuild(pending, questions);
            self.expanded.clear();
            self.unfolded.clear();
            self.open_works.clear();
            self.rewinding = None;
            return Some(last);
        }
        let before = self.transcript.entries().len();
        let first = self.transcript.apply(&records).min(before);
        let after = self.transcript.entries().len();
        if first < after || before != after {
            self.list.splice(first..before, after - first);
        }
        // The server's settings win once it tells of a change, whoever made it.
        if records
            .iter()
            .any(|record| matches!(record.event, muxy_protocol::ThreadEvent::Configured(_)))
        {
            self.requested = None;
        }
        self.records.extend(records);
        Some(last)
    }

    /// Builds the entries again from every record, after older ones arrive or
    /// the thread restarts. `pending` are the approvals known to wait, and
    /// `questions` the questions.
    fn rebuild(&mut self, pending: Vec<Approval>, questions: Vec<muxy_protocol::QuestionRequest>) {
        let mut transcript = Transcript::default();
        transcript.apply(&transcript::visible(&self.records));
        transcript.set_pending(pending);
        transcript.set_pending_questions(questions);
        self.transcript = transcript;
        self.documents.borrow_mut().clear();
        self.selection.unhover();
        // Entries may have moved.
        self.selection.clear();
        self.copied = None;
        if let Some(bar) = &mut self.thread_find {
            bar.finder.forget();
        }
        self.list.reset(self.transcript.entries().len());
    }

    /// Puts older records before those shown, keeping the entries in view
    /// and those expanded.
    fn take_older(&mut self, page: muxy_protocol::ThreadPage) {
        let Some(first) = self.records.first().map(|record| record.seq) else {
            return;
        };
        self.more_before = page.more_before;
        let mut records = page.records;
        records.retain(|record| record.seq < first);
        if records.is_empty() {
            return;
        }
        records.append(&mut self.records);
        self.records = records;
        let shown = self.transcript.entries().len();
        let copied = self.copied;
        // What waits now, not what waited when the thread was opened.
        let pending = self.transcript.pending().to_vec();
        let questions = self.transcript.pending_questions().to_vec();
        self.rebuild(pending, questions);
        let new = self.transcript.entries().len().saturating_sub(shown);
        self.expanded = self.expanded.iter().map(|entry| entry + new).collect();
        self.open_works = self.open_works.iter().map(|entry| entry + new).collect();
        self.copied = copied.map(|entry| entry + new);
        if let Some(bar) = &mut self.thread_find {
            bar.finder.shift(new);
        }
        self.list.scroll_to(gpui::ListOffset {
            item_ix: new,
            offset_in_item: px(0.0),
        });
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let Some(first) = self.records.first().map(|record| record.seq) else {
            return;
        };
        if self.loading_older {
            return;
        }
        self.loading_older = true;
        let task =
            cx.background_spawn(async move { client.thread_history(session, first, HISTORY_PAGE) });
        cx.spawn(async move |this, cx| {
            let page = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading_older = false;
                match page {
                    Ok(page) => view.take_older(page),
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        self.send_with(false, cx);
    }

    /// Whether the message box has something to send.
    fn has_draft(&self, cx: &gpui::App) -> bool {
        !self.input.read(cx).text().trim().is_empty()
            || !self.attachments.is_empty()
            || !self.quotes.is_empty()
    }

    /// Sends what the message box holds: queued while the agent works, or
    /// into the running turn with `steer`. While a queued prompt is edited
    /// it saves the edit instead.
    fn send_with(&mut self, steer: bool, cx: &mut Context<Self>) {
        // Enter puts the chosen completion in.
        if self.completion_open() {
            self.accept_completion(None, cx);
            return;
        }
        // An earlier message being edited goes back to before it.
        if self.rewinding.is_some() {
            self.send_rewound(cx);
            return;
        }
        let typed = self.input.read(cx).text().trim().to_owned();
        if let Some(id) = self.editing {
            // Another app may have sent or removed it meanwhile: then the
            // text goes as a message of its own.
            if self.queue().prompts.iter().any(|queued| queued.id == id) {
                if !typed.is_empty() {
                    self.save_queued_edit(id, typed, cx);
                }
                return;
            }
            self.editing = None;
        }
        let text = quotes::prompt_text(&self.quoted(cx), &typed);
        let images = self.prompt_images();
        self.sending_attachments = self.sent_attachments();

        if (text.is_empty() && images.is_empty())
            || self.preparing > 0
            || self.busy.is_some()
            || self.terminal().is_some()
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.error = Some(tr!("Not connected to the server yet.").to_string());
            cx.notify();
            return;
        };
        self.sending_quotes = self.quotes.iter().map(|quote| quote.id).collect();
        self.busy = Some(Busy::Sending);
        self.error = None;
        if let Some(session) = self.config.session {
            let task = cx.background_spawn(async move {
                client.prompt_thread_with(session, text, images, steer)
            });
            cx.spawn(async move |this, cx| {
                let sent = task.await;
                let _ = this.update(cx, |view, cx| view.sent(sent.map(|()| None), cx));
            })
            .detach();
        } else {
            let start = StartThread {
                plan: self.config.plan,
                project: self.project,
                operation: self.start_operation,
                directory: self.directory.clone(),
                agent: self.config.agent,
                model: self.config.model.clone(),
                access: self.config.access,
                resume: None,
                prompt: Some(text),
                link: None,
                effort: self.config.effort.clone(),
                fast: self.config.fast,
                images,
                origin: None,
            };
            self.start_draft(start, client, cx);
        }
        cx.notify();
    }

    fn sent(
        &mut self,
        result: Result<Option<SessionId>, muxy_client::ClientError>,
        cx: &mut Context<Self>,
    ) {
        self.busy = None;
        match result {
            Ok(started) => {
                self.input.update(cx, |input, cx| input.set_text("", cx));
                self.close_completion(cx);
                let sent = std::mem::take(&mut self.sending_attachments);
                self.clear_sent_attachments(&sent);
                let sent = std::mem::take(&mut self.sending_quotes);
                self.clear_sent_quotes(&sent);
                if let Some(session) = started {
                    self.config.session = Some(session);
                    cx.emit(ThreadViewEvent::Started(session));
                    self.open(cx);
                }
            }
            Err(error) => {
                // The server keeps a failed start under its operation and
                // answers a retry with the same error, so a retry after it
                // refused is a new start. A lost answer keeps the operation,
                // which may have started the thread.
                if matches!(
                    error,
                    muxy_client::ClientError::Server(_) | muxy_client::ClientError::Invalid(_)
                ) {
                    self.start_operation = OperationId::new();
                }
                self.error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Whether one of the pane's text fields, or its selectable transcript,
    /// has focus.
    pub(crate) fn field_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.input.focus_handle(cx).contains_focused(window, cx)
            || self.reading.contains_focused(window, cx)
            || self.draft.field_focused(window, cx)
            || self
                .renaming
                .as_ref()
                .is_some_and(|rename| rename.input.focus_handle(cx).contains_focused(window, cx))
    }

    fn interrupt(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let task = cx.background_spawn(async move { client.interrupt_thread(session) });
        Self::report(task, cx);
    }

    fn answer(&mut self, approval: String, decision: AgentDecision, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let task =
            cx.background_spawn(async move { client.answer_approval(session, approval, decision) });
        Self::report(task, cx);
    }

    /// Shows the error of a request, if it fails.
    fn report(task: Task<Result<(), muxy_client::ClientError>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |view, cx| {
                    view.error = Some(error.to_string());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn state(&self) -> AgentState {
        self.transcript
            .state()
            .or_else(|| self.info.as_ref().map(|info| info.state))
            .unwrap_or(AgentState::Idle)
    }

    fn title(&self) -> String {
        self.known_title()
            .unwrap_or_else(|| tr!("New %@ thread", provider_name(self.config.agent)).to_string())
    }

    /// The title tabs show, once known: a draft's, or the thread's after it
    /// opened. `None` while a saved thread is still opening, so its saved
    /// title stays.
    pub(crate) fn known_title(&self) -> Option<String> {
        let thread = self.transcript.title().map(str::to_owned).or_else(|| {
            self.info
                .as_ref()
                .map(|info| info.title.clone())
                .filter(|title| !title.is_empty())
        });
        match (thread, self.config.session, &self.info) {
            (Some(title), _, _) => Some(title),
            (None, None, _) | (None, Some(_), Some(_)) => {
                Some(tr!("New %@ thread", provider_name(self.config.agent)).to_string())
            }
            (None, Some(_), None) => None,
        }
    }

    /// What the thread works on, such as an issue: the latest change the
    /// records tell of, or what it had when it opened.
    pub(crate) fn thread_link(&self) -> Option<&muxy_protocol::ThreadLink> {
        self.transcript
            .link(self.info.as_ref().and_then(|info| info.link.as_ref()))
    }

    /// The automation that started the thread, if one did.
    pub(crate) fn thread_origin(&self) -> Option<&muxy_protocol::ThreadOrigin> {
        self.info.as_ref().and_then(|info| info.origin.as_ref())
    }

    /// The terminal that has the conversation, while one has it.
    pub(crate) fn terminal(&self) -> Option<SessionId> {
        match self.transcript.holder() {
            Some(Holder::Terminal(terminal)) => Some(terminal),
            Some(Holder::Thread) => None,
            None => self.info.as_ref().and_then(|info| info.terminal),
        }
    }

    /// Why the thread can't continue in a terminal now, or `None` when it
    /// can.
    fn terminal_blocker(&self) -> Option<SharedString> {
        if !resumes_in_terminal(self.config.agent) {
            return Some(tr!(
                "%@ can't continue a conversation in a terminal",
                provider_name(self.config.agent)
            ));
        }
        let ready = self.transcript.ready()
            || self
                .info
                .as_ref()
                .is_some_and(|info| info.agent_session.is_some());
        if !ready {
            return Some(tr!("Send the agent a prompt first"));
        }
        // Handing off ends the turn; the agent finishes or is stopped first.
        matches!(self.state(), AgentState::Working | AgentState::Blocked)
            .then(|| tr!("Wait for the agent to finish, or stop it"))
    }

    /// Hands the thread to a new terminal, which the app opens in a tab.
    fn open_in_terminal(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        if self.busy.is_some() || self.terminal_blocker().is_some() {
            return;
        }
        self.busy = Some(Busy::Switching);
        self.error = None;
        let task = cx.background_spawn(async move { client.open_thread_in_terminal(session) });
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match opened {
                    Ok(terminal) => cx.emit(ThreadViewEvent::OpenedInTerminal(terminal)),
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Takes the conversation back from its terminal, which ends.
    fn take_back(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(terminal)) = (self.client.clone(), self.terminal()) else {
            return;
        };
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(Busy::Switching);
        self.error = None;
        let task = cx.background_spawn(async move { client.thread_from_terminal(terminal) });
        cx.spawn(async move |this, cx| {
            let taken = task.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                if let Err(error) = taken {
                    view.error = Some(error.to_string());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Unfolds or folds a run of the agent's work.
    fn toggle_work(&mut self, first: usize, last: usize, cx: &mut Context<Self>) {
        if !self.open_works.remove(&first) {
            self.open_works.insert(first);
        }
        self.list.splice(first..last + 1, last - first + 1);
        cx.notify();
    }

    fn toggle(&mut self, entry: usize, cx: &mut Context<Self>) {
        if !self.expanded.remove(&entry) {
            self.expanded.insert(entry);
        }
        // A subagent's call shows or hides its tool calls.
        let last = self
            .transcript
            .subagent(entry)
            .map_or(entry, |subagent| subagent.last);
        self.list.splice(entry..last + 1, last - entry + 1);
        cx.notify();
    }
}

impl Drop for ThreadView {
    fn drop(&mut self) {
        self.close_stream();
    }
}

fn same_theme(a: &Theme, b: &Theme) -> bool {
    [
        (a.bg, b.bg),
        (a.fg, b.fg),
        (a.fg_muted, b.fg_muted),
        (a.fg_dim, b.fg_dim),
        (a.surface, b.surface),
        (a.border, b.border),
        (a.hover, b.hover),
        (a.accent, b.accent),
        (a.accent_soft, b.accent_soft),
        (a.accent_foreground, b.accent_foreground),
        (a.warning, b.warning),
        (a.danger, b.danger),
        (a.diff_add, b.diff_add),
        (a.diff_remove, b.diff_remove),
        (a.diff_hunk, b.diff_hunk),
    ]
    .iter()
    .all(|(left, right)| left == right)
        && a.syntax == b.syntax
}

/// Whether the agent's own interface can continue a thread (`claude
/// --resume`, `codex resume`); the server decides, this only greys out the
/// action.
pub(crate) fn resumes_in_terminal(provider: AgentProvider) -> bool {
    matches!(
        provider,
        AgentProvider::Claude | AgentProvider::Codex | AgentProvider::Zai
    )
}

pub(crate) fn provider_name(provider: AgentProvider) -> &'static str {
    match provider {
        AgentProvider::Claude => "Claude",
        AgentProvider::Zai => "Z.ai",
        AgentProvider::Codex => "Codex",
        AgentProvider::Antigravity => "Antigravity",
        other => other.name(),
    }
}

/// The agents a thread can run, in the order the picker offers them.
pub(crate) const THREAD_AGENTS: [AgentProvider; 4] = [
    AgentProvider::Claude,
    AgentProvider::Codex,
    AgentProvider::Antigravity,
    AgentProvider::Zai,
];

/// The agent's logo, drawn in `color` where it is a single color.
pub(crate) fn agent_icon(
    provider: AgentProvider,
    size: gpui::Pixels,
    color: gpui::Hsla,
) -> AnyElement {
    let name = match provider {
        AgentProvider::Claude | AgentProvider::Zai => {
            return gpui::img("icons/provider-claude.svg")
                .size(size)
                .into_any_element();
        }
        AgentProvider::Codex => "codex",
        AgentProvider::Antigravity => "antigravity",
        _ => "terminal",
    };
    let path = if name == "terminal" {
        SharedString::from("icons/terminal.svg")
    } else {
        SharedString::from(format!("icons/provider-{name}.svg"))
    };
    svg()
        .path(path)
        .size(size)
        .text_color(color)
        .into_any_element()
}

fn tool_icon(kind: ToolKind) -> Icon {
    match kind {
        ToolKind::Command => Icon::Terminal,
        ToolKind::Edit => Icon::Pencil,
        ToolKind::Read => Icon::Eye,
        ToolKind::Search => Icon::Search,
        ToolKind::Fetch => Icon::Globe,
        _ => Icon::Sparkles,
    }
}

/// The colour a diff line is drawn in, by how it reads.
fn diff_color(theme: &Theme, line: DiffLine) -> gpui::Hsla {
    match line {
        DiffLine::Added => theme.diff_add,
        DiffLine::Removed => theme.diff_remove,
        DiffLine::Hunk => theme.diff_hunk,
        DiffLine::File => theme.fg,
        DiffLine::Context => theme.fg_muted,
    }
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// At most `max` lines of `text`, and how many were left out.
fn first_lines(text: &str, max: usize) -> (&str, usize) {
    match text.match_indices('\n').nth(max.saturating_sub(1)) {
        Some((at, _)) => (&text[..at], text[at + 1..].lines().count()),
        None => (text, 0),
    }
}

/// The last `max` lines of `text`, and how many came before them.
fn last_lines(text: &str, max: usize) -> (&str, usize) {
    let trimmed = text.trim_end_matches('\n');
    let total = trimmed.lines().count();
    if total <= max {
        return (trimmed, 0);
    }
    let skip = total - max;
    let start = trimmed
        .match_indices('\n')
        .nth(skip - 1)
        .map_or(0, |(at, _)| at + 1);
    (&trimmed[start..], skip)
}

impl ThreadView {
    fn mono(&self, text: &str) -> gpui::Div {
        div()
            .font_family(muxy_ui::font::monospace())
            .text_size(self.rel(11.0))
            .child(SharedString::from(text.to_owned()))
    }

    fn more_line(&self, left: usize) -> AnyElement {
        div()
            .text_size(self.rel(10.0))
            .text_color(self.theme.fg_dim)
            .child(tr!("… %lld more lines", count(left)))
            .into_any_element()
    }

    #[allow(clippy::too_many_lines, reason = "one arm per kind of entry")]
    fn render_entry(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.transcript.entries().get(index) else {
            return div().into_any_element();
        };
        let selector = self.selector(cx);
        let (theme, metrics) = (&self.theme, &self.metrics);
        let expanded = self.expanded.contains(&index);
        self.find_seen.set(
            (self.thread_find.is_some() && matches!(entry, Entry::Prompt(_) | Entry::Reply(_)))
                .then_some((index, 0)),
        );
        let body = match entry {
            Entry::Prompt(text) => {
                let from = self.transcript.sender(index);
                div()
                    .group(find::group(index))
                    .flex()
                    .flex_col()
                    // The user's words are on the right, other threads' on the left.
                    .when(from.is_none(), Styled::items_end)
                    .when(from.is_some(), Styled::items_start)
                    .pt(metrics.spacing5())
                    .child(
                        div()
                            .max_w(relative(0.85))
                            .px(metrics.spacing7())
                            .py(metrics.spacing5())
                            .rounded(metrics.radius_lg())
                            .text_color(theme.fg)
                            .when(from.is_none(), |bubble| bubble.bg(theme.surface))
                            .when(from.is_some(), |bubble| {
                                bubble.border_1().border_color(theme.border)
                            })
                            .when_some(from, |bubble, from| {
                                bubble.child(self.sender_heading(index, from, cx))
                            })
                            .child(self.prompt_body(index, text, &selector)),
                    )
                    .child(self.message_actions(index, text, true, cx))
            }
            Entry::Reply(text) => {
                let column = div()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing5())
                    .children(self.markdown(index, text, &selector, cx));
                div()
                    .group(find::group(index))
                    .flex()
                    .flex_col()
                    .child(column)
                    .child(self.message_actions(index, text, false, cx))
            }
            Entry::Reasoning(text) => {
                let header = self.disclosure(index, Icon::Sparkles, &tr!("Thinking"), expanded, cx);
                div()
                    .flex()
                    .flex_col()
                    .child(header)
                    .when(expanded, |column| {
                        column.child(
                            div()
                                .pl(metrics.spacing7())
                                .text_color(theme.fg_muted)
                                .child(selector.text(
                                    format!("{index}.0"),
                                    text.clone(),
                                    Vec::new(),
                                )),
                        )
                    })
            }
            Entry::Tool(tool) => {
                let status = match tool.ok {
                    None => IconGlyph::new(Icon::Clock, metrics.icon_sm(), theme.warning),
                    Some(true) => IconGlyph::new(Icon::Check, metrics.icon_sm(), theme.diff_add),
                    Some(false) => IconGlyph::new(Icon::CircleX, metrics.icon_sm(), theme.danger),
                };
                let title = if tool.title.is_empty() {
                    tr!("Tool").to_string()
                } else {
                    tool.title.clone()
                };
                let mut header = self
                    .disclosure(index, tool_icon(tool.kind), &title, expanded, cx)
                    .child(div().flex_none().child(status));
                if tool.kind == ToolKind::Subagent {
                    let calls = self.transcript.subagent(index).map_or(0, |run| run.calls);
                    header = header.child(div().flex_none().text_color(theme.fg_dim).child(
                        if calls == 1 {
                            tr!("· 1 tool call")
                        } else {
                            tr!("· %lld tool calls", count(calls))
                        },
                    ));
                }
                let output = if tool.output.is_empty() {
                    None
                } else if expanded {
                    let (shown, left) = first_lines(&tool.output, MAX_LINES);
                    Some((shown, 0, left))
                } else if tool.ok.is_none() {
                    // While it runs, its latest lines.
                    let (shown, before) = last_lines(&tool.output, PREVIEW_LINES);
                    Some((shown, before, 0))
                } else {
                    None
                };
                div().flex().flex_col().child(header).when_some(
                    output,
                    |column, (shown, before, after)| {
                        column.child(
                            div()
                                .ml(metrics.spacing7())
                                .p(metrics.spacing4())
                                .rounded(metrics.radius_md())
                                .bg(theme.surface)
                                .text_color(theme.fg_muted)
                                .when(before > 0, |output| output.child(self.more_line(before)))
                                .child(self.mono_text(shown, format!("{index}.0"), &selector))
                                .when(after > 0, |output| output.child(self.more_line(after))),
                        )
                    },
                )
            }
            Entry::Files(changes) => {
                let label = tr!("Changed %lld files", count(changes.len())).to_string();
                let header = self.disclosure(index, Icon::File, &label, expanded, cx);
                let panel = self
                    .transcript
                    .turn_of(index)
                    .is_some()
                    .then(|| self.open_in_panel(index, cx));
                let mut column = div().flex().flex_col().child(
                    div()
                        .flex()
                        .items_center()
                        .gap(metrics.spacing4())
                        .child(div().flex_1().min_w(px(0.0)).child(header))
                        .children(panel),
                );
                for change in changes {
                    let verb = match change.kind {
                        FileChangeKind::Add => tr!("Added"),
                        FileChangeKind::Delete => tr!("Deleted"),
                        _ => tr!("Edited"),
                    };
                    column = column.child(
                        div()
                            .pl(metrics.spacing7())
                            .flex()
                            .gap(metrics.spacing3())
                            .text_color(theme.fg_muted)
                            .child(verb)
                            .child(self.mono(&change.path).text_color(theme.fg)),
                    );
                    if expanded && let Some(diff) = &change.diff {
                        column = column.child(self.diff(diff));
                    }
                }
                column
            }
            Entry::Diff(diff) => {
                let header = self.disclosure(
                    index,
                    Icon::File,
                    &tr!("Changes in this turn"),
                    expanded,
                    cx,
                );
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(metrics.spacing4())
                            .child(div().flex_1().min_w(px(0.0)).child(header))
                            .child(self.open_in_panel(index, cx)),
                    )
                    .when(expanded, |column| column.child(self.diff(diff)))
            }
            Entry::Approval(approval, answer) => {
                let outcome = match answer {
                    Answer::Waiting => tr!("Waiting for your answer"),
                    Answer::Decided(AgentDecision::Allow) => tr!("Allowed"),
                    Answer::Decided(AgentDecision::AllowForSession) => {
                        tr!("Allowed for this thread")
                    }
                    Answer::Decided(AgentDecision::DenyAndStop) => tr!("Denied and stopped"),
                    Answer::Decided(_) => tr!("Denied"),
                    Answer::Withdrawn => tr!("No longer needed"),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .child(
                        div()
                            .flex()
                            .gap(metrics.spacing3())
                            .items_center()
                            .child(IconGlyph::new(
                                tool_icon(approval.kind),
                                metrics.icon_sm(),
                                theme.warning,
                            ))
                            .child(self.mono(first_lines(&approval.title, 3).0)),
                    )
                    .child(
                        div()
                            .pl(metrics.spacing7())
                            .text_size(self.rel(10.0))
                            .text_color(theme.fg_dim)
                            .child(outcome),
                    )
            }
            Entry::Question(request, reply) => {
                let outcome = match reply {
                    Reply::Waiting => tr!("Waiting for your answer"),
                    Reply::Answered => tr!("Answered"),
                    Reply::Skipped => tr!("Not answered"),
                };
                let asked = request
                    .questions
                    .iter()
                    .map(|question| question.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                div()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .child(
                        div()
                            .flex()
                            .gap(metrics.spacing3())
                            .items_center()
                            .child(IconGlyph::new(
                                Icon::Sparkles,
                                metrics.icon_sm(),
                                theme.warning,
                            ))
                            .child(SharedString::from(first_lines(&asked, 3).0.to_owned())),
                    )
                    .child(
                        div()
                            .pl(metrics.spacing7())
                            .text_size(self.rel(10.0))
                            .text_color(theme.fg_dim)
                            .child(outcome),
                    )
            }
            Entry::Plan(plan) => self.plan_card(index, plan, &selector, cx),
            Entry::Image(image) => div()
                .flex()
                .child(self.render_image(index, image, expanded, cx)),
            Entry::PromptImage(image) => div()
                .flex()
                .justify_end()
                .pt(metrics.spacing5())
                .child(self.render_image(index, image, expanded, cx)),
            Entry::Compacted(automatic) => div()
                .flex()
                .items_center()
                .gap(metrics.spacing4())
                .text_size(self.rel(11.0))
                .text_color(theme.fg_dim)
                .child(div().flex_1().h(px(1.0)).bg(theme.border))
                .child(if *automatic {
                    tr!("Context compacted automatically")
                } else {
                    tr!("Context compacted")
                })
                .child(div().flex_1().h(px(1.0)).bg(theme.border)),
            Entry::Worked(seconds) => div()
                .flex()
                .items_center()
                .gap(metrics.spacing4())
                .text_size(self.rel(11.0))
                .text_color(theme.fg_dim)
                .child(div().flex_1().h(px(1.0)).bg(theme.border))
                .child(tr!(
                    "Worked for %@",
                    transcript::duration(*seconds).as_str()
                ))
                .child(div().flex_1().h(px(1.0)).bg(theme.border)),
            Entry::Limit(limit) => div()
                .text_size(self.rel(11.0))
                .text_color(if limit.reached {
                    theme.danger
                } else {
                    theme.warning
                })
                .child(SharedString::from(meter::limit_text(
                    limit,
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_secs()),
                ))),
            Entry::Notice(tone, text) => div()
                .flex()
                .items_center()
                .gap(metrics.spacing4())
                .text_size(self.rel(11.0))
                .text_color(match tone {
                    // Muted, not dim: who sent a message, and what was
                    // delegated, must stay readable on the light theme.
                    Tone::Info => theme.fg_muted,
                    Tone::Warning => theme.warning,
                    Tone::Error => theme.danger,
                })
                // Wraps in the column: a long warning is the thing to read.
                .child(
                    div()
                        .min_w(px(0.0))
                        .flex_1()
                        .child(SharedString::from(text.clone())),
                )
                .when(self.offers_undo(index), |row| {
                    row.child(self.button(
                        "rewind-undo",
                        tr!("Undo"),
                        false,
                        move |view, cx| view.undo_restore(index, cx),
                        cx,
                    ))
                }),
        };
        if let Some(parent) = self.transcript.parent(index) {
            // A subagent's tool call: inside its row, once that is open.
            return if self.expanded.contains(&parent) && self.row_shown(parent) {
                self.column(
                    div()
                        .pl(metrics.spacing7())
                        .child(body)
                        .text_size(self.metrics.scaled(self.look.font_size))
                        .line_height(relative(self.look.line_spacing.factor())),
                    metrics.spacing5(),
                )
            } else {
                div().into_any_element()
            };
        }
        let body = match self.transcript.work(index).copied() {
            Some(work) => {
                let open = self.open_works.contains(&work.first);
                if index == work.first {
                    div()
                        .flex()
                        .flex_col()
                        .gap(metrics.spacing3())
                        .child(self.work_row(&work, open, cx))
                        .when(open, |column| {
                            column.child(div().pl(metrics.spacing7()).child(body))
                        })
                } else if open {
                    div().pl(metrics.spacing7()).child(body)
                } else {
                    // Folded into its run's row.
                    return div().into_any_element();
                }
            }
            None => body,
        };
        self.column(
            body.text_size(self.metrics.scaled(self.look.font_size))
                .line_height(relative(self.look.line_spacing.factor())),
            metrics.spacing5(),
        )
    }

    /// Whether entry `index` shows its own body right now: not folded into
    /// a collapsed work run, nor inside a subagent row that is hidden or
    /// closed.
    fn row_shown(&self, index: usize) -> bool {
        if let Some(parent) = self.transcript.parent(index) {
            return self.expanded.contains(&parent) && self.row_shown(parent);
        }
        match self.transcript.work(index) {
            // A closed run shows its summary row, not its entries.
            Some(work) => self.open_works.contains(&work.first),
            None => true,
        }
    }

    /// The button above the transcript that loads earlier messages, while
    /// there are some.
    fn earlier_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.more_before.then(|| {
            div()
                .flex()
                .justify_center()
                .py(self.metrics.spacing3())
                .child(self.button(
                    "older",
                    if self.loading_older {
                        tr!("Loading…")
                    } else {
                        tr!("Show earlier messages")
                    },
                    false,
                    Self::load_older,
                    cx,
                ))
                .into_any_element()
        })
    }

    /// The row a run of the agent's work folds into: how long it took and
    /// how many steps, or that it is still working.
    fn work_row(
        &self,
        work: &transcript::Work,
        open: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let running = work.running && self.state() == AgentState::Working;
        let label = if running {
            tr!("Working…").to_string()
        } else {
            tr!(
                "Worked for %@",
                transcript::duration(work.seconds()).as_str()
            )
            .to_string()
        };
        let (first, last) = (work.first, work.last);
        let (failed, unfinished) = self.transcript.entries()[first..=last].iter().fold(
            (0, 0),
            |(failed, unfinished), entry| match entry {
                Entry::Tool(tool) if tool.ok == Some(false) => (failed + 1, unfinished),
                Entry::Tool(tool) if tool.ok.is_none() => (failed, unfinished + 1),
                _ => (failed, unfinished),
            },
        );
        div()
            .id(SharedString::from(format!("thread-work-{first}")))
            .flex()
            .items_center()
            .gap(metrics.spacing3())
            .cursor_pointer()
            .text_color(theme.fg_muted)
            .hover(|row| row.text_color(theme.fg))
            .on_click(cx.listener(move |view, _, _, cx| view.toggle_work(first, last, cx)))
            .child(div().child(SharedString::from(label)))
            .child(div().text_color(theme.fg_dim).child(if work.steps() == 1 {
                tr!("· 1 step")
            } else {
                tr!("· %lld steps", count(work.steps()))
            }))
            // What went wrong, or is not over, must show without opening it.
            .when(failed > 0, |row| {
                row.child(div().text_color(theme.fg_dim).child("·"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(metrics.spacing1())
                            .text_color(theme.danger)
                            .child(IconGlyph::new(Icon::CircleX, metrics.icon_xs(), theme.danger))
                            .child(tr!("%lld failed", count(failed))),
                    )
            })
            .when(unfinished > 0, |row| {
                row.child(div().text_color(theme.fg_dim).child("·"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(metrics.spacing1())
                            .text_color(theme.warning)
                            .child(IconGlyph::new(Icon::Clock, metrics.icon_xs(), theme.warning))
                            .child(tr!("%lld still running", count(unfinished))),
                    )
            })
            .child(IconGlyph::new(
                if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                metrics.icon_xs(),
                theme.fg_dim,
            ))
    }

    /// A prompt as the user wrote it, except that `>` lines show as quotes.
    fn prompt_body(&self, entry: usize, text: &str, selector: &Selector) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut column = div().flex().flex_col().gap(metrics.spacing3());
        for (at, part) in transcript::prompt_parts(text).into_iter().enumerate() {
            let key = format!("{entry}.{at}");
            column = column.child(match part {
                transcript::PromptPart::Quote(quote) => div()
                    .pl(metrics.spacing5())
                    .border_l_2()
                    .border_color(theme.border)
                    .text_color(theme.fg_muted)
                    .child({
                        let marks = self.find_marks(&quote);
                        selector.text(key, quote, marks)
                    }),
                transcript::PromptPart::Text(text) => div().child({
                    let marks = self.find_marks(&text);
                    selector.text(key, text, marks)
                }),
            });
        }
        column.into_any_element()
    }

    /// What the selectable blocks of this view share.
    fn selector(&self, cx: &mut Context<Self>) -> Selector {
        let view = cx.entity();
        let links = view.clone();
        Selector::new(
            self.selection.clone(),
            self.theme.accent.opacity(0.3),
            Some(self.reading.clone()),
            move |window, cx| {
                view.update(cx, |view, cx| {
                    // A plain click selects nothing: typing goes on in the
                    // message box.
                    if view.selection.is_caret() {
                        view.selection.clear();
                        view.input_focus(cx).focus(window, cx);
                    }
                    cx.notify();
                });
            },
        )
        .on_link(move |target, _, cx| {
            links.update(cx, |view, cx| view.open_link(target, cx));
        })
    }

    /// Monospaced text of which the mouse selects.
    fn mono_text(&self, text: &str, key: String, selector: &Selector) -> gpui::Div {
        div()
            .font_family(muxy_ui::font::monospace())
            .text_size(self.rel(11.0))
            .child(selector.text(key, text.to_owned(), self.find_marks(text)))
    }

    /// An image at a size known before it loads, so the list's heights
    /// stay right: the thumbnail, or the image itself once clicked. A pane
    /// narrower than the box shrinks the image inside it. Clicking an image
    /// that failed to load reads it again.
    fn render_image(
        &self,
        index: usize,
        image: &muxy_protocol::ImageEvent,
        opened: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        // Sides are at most 16383 pixels, exact in an f32.
        let side = |pixels: u32| f32::from(u16::try_from(pixels.clamp(1, 16_383)).unwrap_or(1));
        let (width, height) = (side(image.width), side(image.height));
        let scale = if opened {
            (IMAGE_WIDTH / width).min(1.0)
        } else {
            (THUMBNAIL_SIDE / width.max(height)).min(1.0)
        };
        let key = (image.hash.clone(), !opened);
        // The thumbnail stands in while the image itself loads.
        let picture = self.picture(&key, cx).or_else(|| {
            opened
                .then(|| self.ready_picture(&(image.hash.clone(), true)))
                .flatten()
        });
        // Clicking retries only when nothing shows; otherwise it opens or
        // closes, also when the opened image failed over its thumbnail.
        let retry =
            picture.is_none() && matches!(self.pictures.borrow().get(&key), Some(Picture::Failed));
        div()
            .id(SharedString::from(format!("thread-entry-{index}")))
            .w(px((width * scale).max(24.0)))
            .max_w_full()
            .h(px((height * scale).max(24.0)))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .cursor_pointer()
            .on_click(cx.listener(move |view, _, _, cx| {
                if retry {
                    view.pictures.borrow_mut().remove(&key);
                    cx.notify();
                } else {
                    view.toggle(index, cx);
                }
            }))
            .child(match picture {
                Some(image) => gpui::img(image)
                    .size_full()
                    .object_fit(gpui::ObjectFit::Contain)
                    .into_any_element(),
                None => div()
                    .text_size(self.rel(10.0))
                    .text_color(theme.fg_dim)
                    .child(tr!(
                        "Image, %@×%@",
                        image.width.to_string(),
                        image.height.to_string()
                    ))
                    .into_any_element(),
            })
    }

    fn ready_picture(&self, key: &(String, bool)) -> Option<Arc<gpui::Image>> {
        match self.pictures.borrow().get(key) {
            Some(Picture::Ready(image)) => Some(Arc::clone(image)),
            _ => None,
        }
    }

    /// The image under `key` once read; the first ask reads it from the
    /// server in the background.
    fn picture(&self, key: &(String, bool), cx: &mut Context<Self>) -> Option<Arc<gpui::Image>> {
        let mut pictures = self.pictures.borrow_mut();
        match pictures.get(key) {
            Some(Picture::Ready(image)) => return Some(Arc::clone(image)),
            Some(Picture::Loading | Picture::Failed) => return None,
            None => {}
        }
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return None;
        };
        pictures.insert(key.clone(), Picture::Loading);
        let (hash, thumbnail) = key.clone();
        let task =
            cx.background_spawn(async move { client.read_thread_image(session, &hash, thumbnail) });
        let key = key.clone();
        let opening = self.opening;
        cx.spawn(async move |this, cx| {
            let read = task.await;
            let _ = this.update(cx, |view, cx| {
                let mut pictures = view.pictures.borrow_mut();
                match read {
                    // Named by its content: good whichever connection read it.
                    Ok(bytes) => {
                        let image = gpui::Image::from_bytes(gpui::ImageFormat::WEBP, bytes);
                        pictures.insert(key, Picture::Ready(Arc::new(image)));
                    }
                    // A failure on an older connection asks again on this one.
                    Err(_) if view.opening != opening => {
                        pictures.remove(&key);
                    }
                    // Shown as its caption; a click or a new connection
                    // tries again.
                    Err(_) => {
                        pictures.insert(key, Picture::Failed);
                    }
                }
                drop(pictures);
                cx.notify();
            });
        })
        .detach();
        None
    }

    /// A row that shows or hides an entry's details.
    fn disclosure(
        &self,
        index: usize,
        icon: Icon,
        label: &str,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id(SharedString::from(format!("thread-entry-{index}")))
            .flex()
            .items_center()
            .gap(metrics.spacing3())
            .cursor_pointer()
            .text_color(theme.fg_muted)
            .hover(|row| row.text_color(theme.fg))
            .on_click(cx.listener(move |view, _, _, cx| view.toggle(index, cx)))
            .child(IconGlyph::new(
                if expanded {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                metrics.icon_xs(),
                theme.fg_dim,
            ))
            .child(IconGlyph::new(icon, metrics.icon_sm(), theme.fg_muted))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .child(SharedString::from(label.to_owned())),
            )
    }

    fn diff(&self, diff: &str) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let (shown, left) = first_lines(diff, MAX_LINES);
        let mut lines = div()
            .ml(metrics.spacing7())
            .p(metrics.spacing4())
            .rounded(metrics.radius_md())
            .bg(theme.surface)
            .font_family(muxy_ui::font::monospace())
            .text_size(self.rel(11.0))
            .flex()
            .flex_col();
        for line in shown.lines() {
            lines = lines.child(
                div()
                    .text_color(diff_color(theme, transcript::diff_line(line)))
                    .child(SharedString::from(line.to_owned())),
            );
        }
        lines
            .when(left > 0, |lines| lines.child(self.more_line(left)))
            .into_any_element()
    }

    fn button(
        &self,
        id: &str,
        label: SharedString,
        primary: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        div()
            .id(SharedString::from(format!("thread-{id}")))
            .flex_none()
            .h(metrics.control_medium())
            .px(metrics.spacing5())
            .flex()
            .items_center()
            .rounded(metrics.radius_sm())
            .text_size(metrics.font_footnote())
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(primary, |button| {
                button.bg(theme.accent).text_color(theme.accent_foreground)
            })
            .when(!primary, |button| {
                button
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .text_color(theme.fg)
                    .hover(|hover| hover.bg(theme.hover))
            })
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| on_click(view, cx));
            })
            .child(label)
    }

    /// The small action on a turn's inline diff that opens the panel there.
    fn open_in_panel(&self, entry: usize, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        let id = format!("thread-diff-open-{entry}");
        let selector = id.clone();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .flex_none()
            .px(metrics.spacing4())
            .rounded(metrics.radius_sm())
            .cursor_pointer()
            .text_size(metrics.font_caption())
            .text_color(theme.fg_dim)
            .hover(|hover| hover.bg(theme.hover).text_color(theme.fg))
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| view.open_diff_panel_at(entry, None, cx));
            })
            .child(tr!("Open in panel"))
            .into_any_element()
    }

    /// The thread's link as its label and title, opening the URL in the
    /// browser; the URL shows on hover.
    fn link_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let link = self.thread_link()?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let url = link.url.clone();
        let tooltip_theme = theme.clone();
        let tooltip = SharedString::from(link.url.clone());
        let this = cx.entity().downgrade();
        Some(
            div()
                .id("thread-link")
                .flex_shrink_1()
                .min_w(px(0.0))
                .max_w(metrics.scaled(360.0))
                .h(metrics.control_medium())
                .px(metrics.spacing4())
                .flex()
                .items_center()
                .gap(metrics.spacing3())
                .rounded(metrics.radius_sm())
                .border_1()
                .border_color(theme.border)
                .text_size(metrics.font_footnote())
                .cursor_pointer()
                .hover(|hover| hover.bg(theme.hover))
                .tooltip(move |_, cx| {
                    let tooltip = tooltip.clone();
                    cx.new(|_| {
                        muxy_ui::components::Tooltip::new(
                            tooltip,
                            tooltip_theme.raised(),
                            tooltip_theme.fg,
                            tooltip_theme.border,
                            tooltip_theme.bg,
                        )
                    })
                    .into()
                })
                .button_interaction(move |_, _, cx| {
                    let url = url.clone();
                    let _ = this.update(cx, |_, cx| cx.emit(ThreadViewEvent::OpenLink(url)));
                })
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .child(SharedString::from(link.label.clone())),
                )
                .when(!link.title.is_empty(), |chip| {
                    chip.child(
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(theme.fg_muted)
                            .child(SharedString::from(link.title.clone())),
                    )
                })
                .into_any_element(),
        )
    }

    /// "Automation · name" when an automation started the thread; the
    /// trigger shows on hover, and a click opens its page when it has one.
    fn origin_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let origin = self.thread_origin()?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let tooltip_theme = theme.clone();
        let tooltip = origin_tooltip(&origin.trigger);
        let this = cx.entity().downgrade();
        Some(
            div()
                .id("thread-origin")
                .flex_shrink_1()
                .min_w(px(0.0))
                .max_w(metrics.scaled(300.0))
                .h(metrics.control_medium())
                .px(metrics.spacing4())
                .flex()
                .items_center()
                .gap(metrics.spacing3())
                .rounded(metrics.radius_sm())
                .border_1()
                .border_color(theme.border)
                .text_size(metrics.font_footnote())
                .tooltip(move |_, cx| {
                    let tooltip = tooltip.clone();
                    cx.new(|_| {
                        muxy_ui::components::Tooltip::new(
                            tooltip,
                            tooltip_theme.raised(),
                            tooltip_theme.fg,
                            tooltip_theme.border,
                            tooltip_theme.bg,
                        )
                    })
                    .into()
                })
                .when_some(origin.url.clone(), |chip, url| {
                    chip.cursor_pointer()
                        .hover(|hover| hover.bg(theme.hover))
                        .button_interaction(move |_, _, cx| {
                            let url = url.clone();
                            let _ =
                                this.update(cx, |_, cx| cx.emit(ThreadViewEvent::OpenLink(url)));
                        })
                })
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .child(tr!("Automation")),
                )
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(theme.fg_muted)
                        .child(SharedString::from(format!("· {}", origin.label))),
                )
                .into_any_element(),
        )
    }

    /// "Open in Terminal", greyed out with the reason when the agent can't
    /// continue there.
    fn terminal_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = if self.busy == Some(Busy::Switching) {
            tr!("Opening…")
        } else {
            tr!("Open in Terminal")
        };
        let Some(reason) = self.terminal_blocker() else {
            return self
                .button("open-in-terminal", label, false, Self::open_in_terminal, cx)
                .into_any_element();
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        let tooltip_theme = theme.clone();
        div()
            .id("thread-open-in-terminal")
            .flex_none()
            .h(metrics.control_medium())
            .px(metrics.spacing5())
            .flex()
            .items_center()
            .rounded(metrics.radius_sm())
            .text_size(metrics.font_footnote())
            .font_weight(FontWeight::MEDIUM)
            .border_1()
            .border_color(theme.border)
            .text_color(theme.fg_dim)
            .tooltip(move |_, cx| {
                let reason = reason.clone();
                cx.new(|_| {
                    muxy_ui::components::Tooltip::new(
                        reason,
                        tooltip_theme.raised(),
                        tooltip_theme.fg,
                        tooltip_theme.border,
                        tooltip_theme.bg,
                    )
                })
                .into()
            })
            .child(label)
            .into_any_element()
    }

    /// Stands in for the composer while a terminal has the conversation.
    fn handed_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .p(metrics.spacing6())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .child(
                        div()
                            .text_size(metrics.font_body())
                            .text_color(theme.fg)
                            .child(tr!("Open in a terminal")),
                    )
                    .child(
                        div()
                            .text_size(metrics.font_footnote())
                            .text_color(theme.fg_muted)
                            .child(tr!(
                                "%@ continues there. Take it back to go on here; the terminal closes.",
                                provider_name(self.config.agent)
                            )),
                    ),
            )
            .child(self.button(
                "take-back",
                if self.busy == Some(Busy::Switching) {
                    tr!("Taking back…")
                } else {
                    tr!("Take Back")
                },
                true,
                Self::take_back,
                cx,
            ))
            .into_any_element()
    }

    fn approval_bar(&self, approval: &Approval, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let decide = |decision: AgentDecision| {
            let id = approval.id.clone();
            move |view: &mut Self, cx: &mut Context<Self>| view.answer(id.clone(), decision, cx)
        };
        let (shown, left) = first_lines(&approval.title, 12);
        let card = div()
            .flex()
            .flex_col()
            .gap(metrics.spacing4())
            .p(metrics.spacing6())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.warning)
            .bg(theme.surface)
            .child(
                div()
                    .text_size(metrics.font_footnote())
                    .text_color(theme.warning)
                    .child(tr!("The agent asks to run:")),
            )
            .child(self.mono(shown).text_color(theme.fg))
            .when(left > 0, |bar| bar.child(self.more_line(left)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(metrics.spacing4())
                    .child(self.button(
                        "allow",
                        tr!("Allow once"),
                        true,
                        decide(AgentDecision::Allow),
                        cx,
                    ))
                    .when(approval.can_allow_for_session, |row| {
                        row.child(self.button(
                            "allow-session",
                            tr!("Allow for this thread"),
                            false,
                            decide(AgentDecision::AllowForSession),
                            cx,
                        ))
                    })
                    .child(self.button("deny", tr!("Deny"), false, decide(AgentDecision::Deny), cx))
                    .child(self.button(
                        "deny-stop",
                        tr!("Deny and stop"),
                        false,
                        decide(AgentDecision::DenyAndStop),
                        cx,
                    )),
            );
        div()
            .flex_none()
            .child(self.column(card, metrics.spacing3()))
            .into_any_element()
    }

    /// The project's name in the header, with its folder on hover.
    fn place_chip(&self) -> Option<AnyElement> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let place = self.place.as_ref()?;
        let tooltip_theme = theme.clone();
        let tooltip = SharedString::from(place.folder.clone());
        Some(
            div()
                .id("thread-project")
                .flex_none()
                .flex()
                .items_center()
                .gap(metrics.spacing2())
                .max_w(metrics.scaled(220.0))
                .text_size(metrics.font_caption())
                .text_color(theme.fg_muted)
                .tooltip(move |_, cx| {
                    let (tooltip, theme) = (tooltip.clone(), tooltip_theme.clone());
                    cx.new(|_| {
                        muxy_ui::components::Tooltip::new(
                            tooltip,
                            theme.raised(),
                            theme.fg,
                            theme.border,
                            theme.bg,
                        )
                    })
                    .into()
                })
                .child(IconGlyph::new(
                    Icon::Folder,
                    metrics.icon_xs(),
                    theme.fg_dim,
                ))
                .child(
                    div()
                        .truncate()
                        .child(SharedString::from(place.project.clone())),
                )
                .into_any_element(),
        )
    }

    fn composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let notice = match &self.phase {
            Phase::Closed(reason) if !reason.is_empty() => Some(reason.clone()),
            Phase::Closed(_) => Some(tr!("The thread closed.").to_string()),
            Phase::Failed(error) => Some(error.clone()),
            _ => None,
        };
        let reopen =
            matches!(self.phase, Phase::Closed(_) | Phase::Failed(_)) && self.client.is_some();
        let content = div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .when_some(notice, |column, notice| {
                column.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(metrics.spacing4())
                        .text_size(metrics.font_footnote())
                        .text_color(theme.warning)
                        .child(div().flex_1().child(SharedString::from(notice)))
                        .when(reopen, |row| {
                            row.child(self.button(
                                "reopen",
                                tr!("Open again"),
                                false,
                                Self::open,
                                cx,
                            ))
                        }),
                )
            })
            .when_some(self.error.clone(), |column, error| {
                column.child(
                    div()
                        .text_size(metrics.font_footnote())
                        .text_color(theme.danger)
                        .child(SharedString::from(error)),
                )
            })
            .when_some(
                self.terminal()
                    .filter(|_| matches!(self.phase, Phase::Open)),
                |column, _| column.child(self.handed_banner(cx)),
            )
            .when(
                self.terminal().is_none() || !matches!(self.phase, Phase::Open),
                |column| column.child(self.input_row(cx)),
            );
        div()
            .flex_none()
            .pb(metrics.spacing5())
            .child(self.column(content, metrics.spacing3()))
            .into_any_element()
    }

    /// How full the agent's context is: a short bar and its share, which
    /// warns near the end. `None` until the agent says how big the context
    /// is.
    fn context_meter(&self) -> Option<AnyElement> {
        let meter = meter::Meter::of(&self.transcript.usage()?)?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let color = match meter.level() {
            meter::Level::Normal => theme.fg_muted,
            meter::Level::Warning => theme.warning,
            meter::Level::Error => theme.danger,
        };
        let tooltip_theme = theme.clone();
        let tooltip = SharedString::from(meter.tooltip());
        let bar = metrics.scaled(28.0);
        Some(
            div()
                .id("thread-context")
                .debug_selector(|| "thread-context".into())
                .flex_none()
                .flex()
                .items_center()
                .gap(metrics.spacing3())
                .text_size(metrics.font_caption())
                .text_color(color)
                .tooltip(move |_, cx| {
                    let tooltip = tooltip.clone();
                    cx.new(|_| {
                        muxy_ui::components::Tooltip::new(
                            tooltip,
                            tooltip_theme.raised(),
                            tooltip_theme.fg,
                            tooltip_theme.border,
                            tooltip_theme.bg,
                        )
                    })
                    .into()
                })
                .child(
                    div()
                        .w(bar)
                        .h(px(4.0))
                        .rounded_full()
                        .bg(theme.surface)
                        .child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(color)
                                .w(bar * (f32::from(meter.percent()) / 100.0)),
                        ),
                )
                .child(tr!("%lld%%", i64::from(meter.percent())))
                .into_any_element(),
        )
    }

    /// The agent works on a turn, which Stop ends.
    fn running(&self) -> bool {
        matches!(self.phase, Phase::Open)
            && matches!(self.state(), AgentState::Working | AgentState::Blocked)
    }

    /// The round button at the composer's corner: send, or stop the turn
    /// while the agent works and nothing is typed.
    fn send_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        // While the agent works and nothing is typed the button stops it;
        // with a message it queues it.
        let stop = self.running() && !self.has_draft(cx) && self.editing.is_none();
        let sending = self.busy == Some(Busy::Sending);
        let this = cx.entity().downgrade();
        let size = metrics.control_medium();
        div()
            .id("thread-send")
            .flex_none()
            .size(size)
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(theme.accent)
            .cursor_pointer()
            .when(sending, |button| button.opacity(0.5))
            .hover(|button| button.opacity(0.85))
            .button_interaction(move |_, _, cx| {
                let _ = this.update(cx, |view, cx| {
                    if stop {
                        view.interrupt(cx);
                    } else {
                        view.send(cx);
                    }
                });
            })
            .child(IconGlyph::new(
                if stop { Icon::Stop } else { Icon::ArrowUp },
                metrics.icon_sm(),
                theme.accent_foreground,
            ))
    }

    /// While the agent works and a message is typed: stop the turn, or
    /// send the message into it.
    fn steer_buttons(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if !self.running() || !self.has_draft(cx) || self.editing.is_some() {
            return Vec::new();
        }
        let (theme, metrics) = (&self.theme, &self.metrics);
        vec![
            div()
                .id("thread-stop")
                .debug_selector(|| "thread-stop".into())
                .flex_none()
                .p(metrics.spacing2())
                .rounded(metrics.radius_md())
                .cursor_pointer()
                .hover(|button| button.bg(theme.hover))
                .on_click(cx.listener(|view, _, _, cx| view.interrupt(cx)))
                .child(IconGlyph::new(
                    Icon::Stop,
                    metrics.icon_sm(),
                    theme.fg_muted,
                ))
                .into_any_element(),
            div()
                .id("thread-steer")
                .debug_selector(|| "thread-steer".into())
                .flex_none()
                .px(metrics.spacing4())
                .py(metrics.spacing1())
                .rounded_full()
                .border_1()
                .border_color(theme.accent)
                .cursor_pointer()
                .text_size(metrics.font_footnote())
                .text_color(theme.accent)
                .hover(|button| button.bg(theme.hover))
                .on_click(cx.listener(|view, _, _, cx| view.send_with(true, cx)))
                .child(tr!("Steer"))
                .into_any_element(),
        ]
    }

    fn input_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .child(
                div()
                    .key_context(if self.completion_open() {
                        "ThreadComposer ThreadCompletion"
                    } else {
                        "ThreadComposer"
                    })
                    .on_action(cx.listener(|view, _: &CompletionNext, _, cx| {
                        view.move_completion(1, cx);
                    }))
                    .on_action(cx.listener(|view, _: &CompletionPrevious, _, cx| {
                        view.move_completion(-1, cx);
                    }))
                    .on_action(cx.listener(|view, _: &CompletionAccept, _, cx| {
                        view.accept_completion(None, cx);
                    }))
                    .on_action(cx.listener(|view, _: &CompletionDismiss, _, cx| {
                        view.close_completion(cx);
                    }))
                    .on_action(cx.listener(|view, _: &Send, _, cx| view.send(cx)))
                    .on_action(cx.listener(|view, _: &Steer, _, cx| view.send_with(true, cx)))
                    .on_action(cx.listener(|view, _: &Newline, _, cx| {
                        view.input
                            .update(cx, |input, cx| input.insert_at_selection("\n", cx));
                    }))
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing3())
                    .px(metrics.spacing5())
                    .pt(metrics.spacing4())
                    .pb(metrics.spacing3())
                    .rounded(metrics.radius_lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .children(self.completion_list(cx))
                    .children(self.rewind_panel(cx))
                    .children(self.background_row())
                    .children(self.held_row(cx))
                    .children(self.queue_panel(cx))
                    .children(self.quotes_row(cx))
                    .children(self.attachments_row(cx))
                    .child(muxy_ui::text_input::growing_input(&self.input))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(metrics.spacing3())
                            .child(self.attach_button(cx))
                            .child(agent_icon(
                                self.config.agent,
                                metrics.icon_sm(),
                                theme.fg_muted,
                            ))
                            .children(self.settings_controls(cx))
                            .child(div().flex_1())
                            .children(self.context_meter())
                            .children(self.steer_buttons(cx))
                            .child(self.send_button(cx)),
                    ),
            )
            .into_any_element()
    }
}

impl ThreadView {
    /// The conversation with the diff panel beside it, or the panel alone in
    /// a narrow pane.
    fn content_row(
        &self,
        body: AnyElement,
        approval: Option<Approval>,
        question: Option<AnyElement>,
        panel_open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .when(!(panel_open && self.diff_panel_is_full()), |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .child(body)
                        .when_some(approval, |column, approval| {
                            column.child(self.approval_bar(&approval, cx))
                        })
                        .children(question)
                        .child(self.composer(cx)),
                )
            })
            .when(panel_open, |row| row.child(self.diff_panel(cx)))
            .into_any_element()
    }
}

impl Render for ThreadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_question(cx);
        self.refresh_find();
        let theme = self.theme.clone();
        let body = if self.is_draft() {
            self.draft_body(cx)
        } else {
            let list = gpui::list(
                self.list.clone(),
                cx.processor(|view, index: usize, _, cx| view.render_entry(index, cx)),
            )
            .size_full();
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .children(self.earlier_button(cx))
                .children(self.find_bar(cx))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .relative()
                        .child(list)
                        .children(self.link_hint(cx)),
                )
                // Scrolling moves the link from under the pointer.
                .on_scroll(cx.listener(|view, _, _, cx| {
                    if view.selection.unhover() {
                        cx.notify();
                    }
                }))
                // Selected text can be quoted from a pill at its end.
                .children(self.quote_pill(cx))
                // Selected text copies when the transcript has focus.
                .key_context("ThreadTranscript")
                .track_focus(&self.reading)
                .on_action(cx.listener(|view, _: &CopySelection, _, cx| view.copy_selection(cx)))
                .on_action(cx.listener(|view, _: &ClearSelection, window, cx| {
                    view.selection.clear();
                    view.input_focus(cx).focus(window, cx);
                    cx.notify();
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|view, _, _, cx| {
                        // A press on no text drops the selection.
                        let held = view.selection.take_pressed();
                        if !held && view.selection.is_active() {
                            view.selection.clear();
                            cx.notify();
                        }
                    }),
                )
                .into_any_element()
        };
        let approval = self.transcript.pending().first().cloned();
        let question = self.question_bar(cx);
        let panel_open = self.diff_panel.open && !matches!(self.phase, Phase::Draft);
        div()
            .id("thread-view")
            .debug_selector(|| "thread-view".into())
            .key_context("ThreadView")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|view, _: &IncreaseTextSize, _, cx| view.zoom_text(Some(1.0), cx)),
            )
            .on_action(
                cx.listener(|view, _: &DecreaseTextSize, _, cx| view.zoom_text(Some(-1.0), cx)),
            )
            .on_action(cx.listener(|view, _: &ResetTextSize, _, cx| view.zoom_text(None, cx)))
            .on_action(cx.listener(|view, _: &ToggleDiffPanel, _, cx| view.toggle_diff_panel(cx)))
            .on_action(cx.listener(|view, _: &OpenFind, window, cx| view.open_find(window, cx)))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.bg)
            .text_color(theme.fg)
            .child(self.pane_meter())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(ThreadViewEvent::Focus)),
            )
            .drag_over::<gpui::ExternalPaths>({
                let accent = theme.accent;
                move |style, _, _, _| style.border_2().border_color(accent)
            })
            .on_drop(cx.listener(|view, paths: &gpui::ExternalPaths, _, cx| {
                if view.terminal().is_none() && !view.attach_files(paths.paths().to_vec(), cx) {
                    view.error = Some(tr!("Only images can be attached to a message.").to_string());
                    cx.notify();
                }
            }))
            .child(if self.is_draft() {
                self.draft_header(cx)
            } else {
                self.header(cx)
            })
            .child(if self.is_draft() {
                body
            } else {
                self.content_row(body, approval, question, panel_open, cx)
            })
    }
}

/// The style of the message box at a reading text size: the box's text is
/// as large as the transcript's body text, which it follows.
fn input_style(theme: &Theme, metrics: Metrics, look: &ThreadReadingSettings) -> InputStyle {
    InputStyle {
        font_size: metrics.scaled(look.font_size),
        line_height: metrics.scaled(look.font_size * 1.45),
        ..InputStyle::field(theme, &metrics)
    }
}

impl ThreadView {
    /// `content` in the thread's reading column: centred in the pane and
    /// no wider than the reading width setting (any width when it is 0),
    /// with `vertical` room above and below.
    fn column(&self, content: impl IntoElement, vertical: gpui::Pixels) -> AnyElement {
        let metrics = &self.metrics;
        let max = self.look.max_width;
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(metrics.spacing9())
            .py(vertical)
            .child(
                div()
                    .w_full()
                    .when(max > 0.0, |column| column.max_w(metrics.scaled(max)))
                    .child(content),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use muxy_protocol::{
        ApprovalResolvedEvent, ItemText, PromptEvent, ThreadEvent, ThreadPage, ThreadSettings,
        TurnFinishedEvent, TurnOutcome,
    };

    fn record(seq: u64, event: ThreadEvent) -> ThreadRecord {
        ThreadRecord {
            seq,
            time: 0,
            event,
        }
    }

    fn prompt(seq: u64, text: &str) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::Prompt(PromptEvent {
                text: text.into(),
                images: Vec::new(),
                steer: false,
                from: None,
            }),
        )
    }

    fn approval(id: &str) -> Approval {
        Approval {
            id: id.into(),
            kind: ToolKind::Command,
            title: "make".into(),
            item: None,
            can_allow_for_session: false,
        }
    }

    pub(super) fn opened(
        records: Vec<ThreadRecord>,
        restart: Option<u64>,
        pending: Vec<Approval>,
    ) -> ThreadOpened {
        ThreadOpened {
            channel: muxy_protocol::ChannelId(1),
            info: ThreadInfo {
                provider: AgentProvider::Codex,
                title: "fix".into(),
                state: AgentState::Blocked,
                agent_session: None,
                model: None,
                pending,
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
            records,
            more_before: true,
            restart,
        }
    }

    fn view(cx: &mut TestAppContext) -> Entity<ThreadView> {
        let mut config = ThreadPane::new(AgentProvider::Codex);
        config.session = SessionId::new(3);
        cx.new(|cx| {
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        })
    }

    #[gpui::test]
    fn quoting_the_selection_keeps_it_as_a_chip_until_the_send_succeeds(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            let key = SharedString::from("0.0.0");
            let text = SharedString::from("the agent said this");
            view.selection.begin(&key, &text, 4, 2);
            view.selection.finish();
            view.quote_selection(window, cx);
            assert_eq!(view.quotes.len(), 1);
            assert!(!view.selection.is_active(), "quoting drops the selection");
            assert!(view.has_draft(cx), "a quote alone can be sent");
            view.quotes[0]
                .comment
                .update(cx, |input, cx| input.set_text("why?", cx));
            assert_eq!(
                quotes::prompt_text(&view.quoted(cx), "ok"),
                "> agent\nwhy?\n\nok"
            );
            // A failed send keeps the chip; a successful one clears it.
            view.sending_quotes = vec![view.quotes[0].id];
            view.sent(
                Err(muxy_client::ClientError::Invalid(
                    muxy_protocol::ErrorCode::BadRequest,
                )),
                cx,
            );
            assert_eq!(view.quotes.len(), 1);
            view.sending_quotes = vec![view.quotes[0].id];
            view.sent(Ok(None), cx);
            assert!(view.quotes.is_empty());
        });
    }

    fn reply(seq: u64, text: &str) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::Text(ItemText {
                item: format!("m{seq}"),
                text: text.into(),
            }),
        )
    }

    #[gpui::test]
    fn a_subagents_calls_show_only_while_their_row_is_shown(cx: &mut TestAppContext) {
        let call = |seq: u64, item: &str, kind, parent: Option<&str>| {
            record(
                seq,
                ThreadEvent::ToolStarted(muxy_protocol::ToolStarted {
                    item: item.into(),
                    kind,
                    title: item.into(),
                    parent: parent.map(str::to_owned),
                }),
            )
        };
        let view = view(cx);
        view.update(cx, |view, cx| {
            view.opened(opened(
                vec![
                    record(
                        1,
                        ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
                    ),
                    // 0: the subagent; 1: its nested subagent; 2: that one's call.
                    call(2, "task", ToolKind::Subagent, None),
                    call(3, "inner", ToolKind::Subagent, Some("task")),
                    call(4, "read", ToolKind::Read, Some("inner")),
                ],
                None,
                Vec::new(),
            ));
            assert_eq!(view.transcript.parent(1), Some(0));
            assert_eq!(view.transcript.parent(2), Some(1));
            // Folded into a closed run: only the run's row shows.
            assert!(!view.row_shown(0));
            view.toggle(0, cx);
            view.toggle(1, cx);
            assert!(!view.row_shown(1), "its subagent's row is folded away");
            assert!(!view.row_shown(2));
            view.toggle_work(0, 0, cx);
            assert!(view.row_shown(0));
            assert!(view.row_shown(1));
            assert!(view.row_shown(2));
            // Closing the outer subagent hides the nested one and its call.
            view.toggle(0, cx);
            assert!(!view.row_shown(1));
            assert!(!view.row_shown(2), "a hidden ancestor hides it too");
            view.toggle(0, cx);
            view.toggle_work(0, 0, cx);
            assert!(!view.row_shown(0));
            assert!(!view.row_shown(1), "a collapsed run hides the children");
            assert!(!view.row_shown(2));
        });
    }

    #[gpui::test]
    fn find_steps_through_the_messages_and_the_bar_closes_with_escape(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.opened(opened(
                vec![
                    prompt(1, "Where is the Fox?"),
                    reply(2, "The **fox** is here."),
                ],
                None,
                Vec::new(),
            ));
            view.open_find(window, cx);
            let input = view.thread_find.as_ref().expect("open").input.clone();
            input.update(cx, |input, cx| input.replace_selection("FOX", cx));
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            let bar = view.thread_find.as_ref().expect("open");
            assert_eq!(bar.finder.count_text(), "1 of 2");
            view.step_find(false, cx);
            let bar = view.thread_find.as_ref().expect("open");
            assert_eq!(bar.finder.current().map(|found| found.entry), Some(1));
            view.step_find(false, cx);
            let bar = view.thread_find.as_ref().expect("open");
            assert_eq!(bar.finder.current().map(|found| found.entry), Some(0));
            view.step_find(true, cx);
            let bar = view.thread_find.as_ref().expect("open");
            assert_eq!(bar.finder.count_text(), "2 of 2");
            // A new reply streams in; the current match stays where it was.
            view.take_records(vec![reply(3, "Another fox.")]);
            view.refresh_find();
            let bar = view.thread_find.as_ref().expect("open");
            assert_eq!(bar.finder.count_text(), "2 of 3");
            view.close_find(window, cx);
            assert!(view.thread_find.is_none());
        });
    }

    #[gpui::test]
    fn a_whole_message_is_copied_and_quoted_as_written(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            let text = "# Plan\n\n- **one**\n- two";
            view.copy_message(0, text, cx);
            assert_eq!(view.copied, Some(0));
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(text.to_owned())
            );
            view.quote_text(text, window, cx);
            view.quote_text(text, window, cx);
            assert_eq!(view.quotes.len(), 1, "the same message is quoted once");
            assert_eq!(view.quotes[0].text, text);
        });
    }

    #[gpui::test]
    fn dragging_over_a_paragraph_and_list_items_selects_across_them(cx: &mut TestAppContext) {
        use gpui::{Modifiers, point};
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.0), px(700.0)));
        let reply =
            "Intro paragraph here\n\n- **Tree placement:** first item\n- Second item\n- Third item";
        view.update(cx, |view, _| {
            view.opened(opened(
                vec![
                    prompt(1, "hi"),
                    record(
                        2,
                        ThreadEvent::TextDelta(ItemText {
                            item: "a".into(),
                            text: reply.into(),
                        }),
                    ),
                    record(
                        3,
                        ThreadEvent::TurnFinished(TurnFinishedEvent {
                            outcome: TurnOutcome::Completed,
                        }),
                    ),
                ],
                None,
                Vec::new(),
            ));
        });
        // Blocks are tracked once something is selected: a caret in the
        // paragraph first, so they report where they are drawn.
        let keys: Vec<SharedString> = ["1.0.0", "1.0.2", "1.0.3", "1.0.4"]
            .into_iter()
            .map(SharedString::from)
            .collect();
        view.update(cx, |view, _| {
            view.selection
                .begin(&keys[0], &SharedString::from("Intro paragraph here"), 0, 1);
            view.selection.finish();
        });
        view.update(cx, |_, cx| cx.notify());
        cx.simulate_resize(gpui::size(px(900.0), px(701.0)));
        let bounds = |key: &SharedString| {
            view.read_with(cx, |view, _| view.selection.bounds_of(key))
                .expect("block drawn")
        };
        let (paragraph, label, third) = (bounds(&keys[0]), bounds(&keys[1]), bounds(&keys[3]));
        assert!(paragraph.top() < label.top() && label.top() < third.top());

        // Press inside the paragraph, drag to the middle of the third item.
        let start = point(paragraph.left() + px(40.0), paragraph.center().y);
        let end = point(third.left() + px(30.0), third.center().y);
        cx.simulate_mouse_move(start, None, Modifiers::none());
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        let selected = view
            .read_with(cx, |view, _| view.selection.selected())
            .expect("something selected");
        let lines: Vec<&str> = selected.lines().collect();
        // A blank line sits between the paragraph and the list.
        assert_eq!(lines.len(), 5, "{selected:?}");
        assert!(lines[0].starts_with("paragraph") || lines[0].ends_with("here"));
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "- Tree placement: first item");
        assert_eq!(lines[3], "- Second item");
        assert!(lines[4].starts_with("- Thi") && lines[4].len() < "- Third item".len());

        // Dragging below everything takes the rest of the last block.
        let below = point(end.x, third.bottom() + px(300.0));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(below, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        let selected = view
            .read_with(cx, |view, _| view.selection.selected())
            .expect("something selected");
        assert!(selected.ends_with("- Third item"), "{selected:?}");
    }

    #[gpui::test]
    fn reopening_catches_up_restarts_and_skips_repeats(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            // A saved thread keeps its tab's title until it opens.
            assert_eq!(view.known_title(), None);
            assert_eq!(
                view.opened(opened(
                    vec![prompt(4, "a"), prompt(5, "b")],
                    None,
                    Vec::new()
                )),
                Some(5)
            );
            assert_eq!(view.known_title().as_deref(), Some("fix"));
            // Records it has already, then new ones.
            assert_eq!(
                view.take_records(vec![prompt(5, "b"), prompt(6, "c")]),
                Some(6)
            );
            assert_eq!(view.transcript.entries().len(), 3);
            // A reconnect that restarts inside a merged chunk drops from there.
            view.opened(opened(
                vec![prompt(5, "B"), prompt(9, "d")],
                Some(5),
                Vec::new(),
            ));
            let seqs: Vec<u64> = view.records.iter().map(|record| record.seq).collect();
            assert_eq!(seqs, [4, 5, 9]);
            assert_eq!(view.transcript.entries()[1], Entry::Prompt("B".into()));
        });
    }

    /// The header shows the link the thread opened with until the records
    /// tell of a change.
    #[gpui::test]
    fn the_header_follows_the_threads_link(cx: &mut TestAppContext) {
        let issue = |number: u32| muxy_protocol::ThreadLink {
            label: format!("ATUR-{number}"),
            title: "Links".into(),
            url: format!("https://app.diatur.com/atur/issues/{number}"),
        };
        let linked = |seq, link| {
            record(
                seq,
                ThreadEvent::Linked(muxy_protocol::LinkedEvent { link }),
            )
        };
        let view = view(cx);
        view.update(cx, |view, _| {
            let mut first = opened(vec![prompt(4, "a")], None, Vec::new());
            first.info.link = Some(issue(11));
            view.opened(first);
            assert_eq!(view.thread_link(), Some(&issue(11)));
            view.take_records(vec![linked(5, Some(issue(12)))]);
            assert_eq!(view.thread_link(), Some(&issue(12)));
            view.take_records(vec![linked(6, None)]);
            assert_eq!(view.thread_link(), None);
            // Reopened later: the info has the latest link, as do the records.
            let mut again = opened(vec![linked(7, Some(issue(13)))], None, Vec::new());
            again.info.link = Some(issue(13));
            view.opened(again);
            assert_eq!(view.thread_link(), Some(&issue(13)));
        });
    }

    /// An automation's thread shows its mark; a thread a person started has none.
    #[gpui::test]
    fn the_header_shows_the_automation_that_started_the_thread(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, cx| {
            view.opened(opened(vec![prompt(4, "a")], None, Vec::new()));
            assert!(view.thread_origin().is_none());
            assert!(view.origin_chip(cx).is_none());
            let mut by_automation = opened(vec![prompt(4, "a")], None, Vec::new());
            by_automation.info.origin = Some(muxy_protocol::ThreadOrigin {
                label: "Nightly check".into(),
                trigger: "schedule".into(),
                url: None,
            });
            view.opened(by_automation);
            assert_eq!(
                view.thread_origin().map(|origin| origin.label.as_str()),
                Some("Nightly check")
            );
            assert!(view.origin_chip(cx).is_some());
        });
    }

    /// The header names the parent and counts each child once, whether the
    /// server or the records told of it.
    #[gpui::test]
    fn the_header_shows_the_threads_around_a_thread(cx: &mut TestAppContext) {
        let named = |id: u64, title: &str| muxy_protocol::ThreadRef {
            session: SessionId::new(id).expect("an ID"),
            title: title.into(),
        };
        let view = view(cx);
        view.update(cx, |view, cx| {
            view.opened(opened(vec![prompt(4, "a")], None, Vec::new()));
            assert!(view.family_chips(cx).is_empty());
            let mut inside = opened(vec![prompt(4, "a")], None, Vec::new());
            inside.info.family = Some(muxy_protocol::ThreadFamily {
                parent: Some(named(7, "Release")),
                children: vec![named(8, "Tests")],
            });
            view.opened(inside);
            view.take_records(vec![
                record(5, ThreadEvent::Delegated(named(8, "Tests"))),
                record(6, ThreadEvent::Delegated(named(9, "Docs"))),
            ]);
            assert_eq!(view.family_chips(cx).len(), 2);
            assert_eq!(
                view.child_threads(),
                [&named(8, "Tests"), &named(9, "Docs")]
            );

            // What waits for the user shows until the records say it no
            // longer does.
            assert!(view.held_row(cx).is_none());
            let mut stopped = opened(vec![prompt(4, "a")], None, Vec::new());
            stopped.info.held = Some(muxy_protocol::Held {
                reason: muxy_protocol::HeldReason::Stopped,
                waiting: 1,
            });
            view.opened(stopped);
            assert!(view.held_row(cx).is_some());
            let nothing = muxy_protocol::HeldEvent { held: None };
            view.take_records(vec![record(7, ThreadEvent::Held(nothing))]);
            assert!(view.held_row(cx).is_none());
        });
    }

    #[gpui::test]
    fn earlier_history_keeps_answered_approvals_answered(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            // Opened while "p1", asked before the records shown, waits.
            view.opened(opened(vec![prompt(10, "go")], None, vec![approval("p1")]));
            assert_eq!(view.transcript.pending().len(), 1);
            view.take_records(vec![record(
                11,
                ThreadEvent::ApprovalResolved(ApprovalResolvedEvent {
                    id: "p1".into(),
                    decision: Some(AgentDecision::Allow),
                }),
            )]);
            assert!(view.transcript.pending().is_empty());
            view.expanded.insert(0);

            view.take_older(ThreadPage {
                records: vec![
                    prompt(1, "old"),
                    record(
                        2,
                        ThreadEvent::TextDelta(ItemText {
                            item: "a".into(),
                            text: "hi".into(),
                        }),
                    ),
                    record(
                        3,
                        ThreadEvent::TurnFinished(TurnFinishedEvent {
                            outcome: TurnOutcome::Completed,
                        }),
                    ),
                ],
                more_before: false,
            });
            assert!(view.transcript.pending().is_empty());
            assert!(!view.more_before);
            assert_eq!(view.transcript.entries().len(), 3);
            // The entry expanded before is still the one expanded.
            assert!(view.expanded.contains(&2));
        });
    }

    #[gpui::test]
    fn earlier_history_keeps_copied_on_its_message_and_a_rebuild_clears_it(
        cx: &mut TestAppContext,
    ) {
        let view = view(cx);
        view.update(cx, |view, _| {
            view.opened(opened(vec![prompt(10, "go")], None, Vec::new()));
            view.copied = Some(0);
            view.take_older(ThreadPage {
                records: vec![prompt(1, "old"), prompt(2, "older")],
                more_before: false,
            });
            assert_eq!(view.transcript.entries().len(), 3);
            assert_eq!(view.copied, Some(2));
            view.rebuild(Vec::new(), Vec::new());
            assert_eq!(view.copied, None);
        });
    }

    fn question_option(label: &str) -> muxy_protocol::QuestionOption {
        muxy_protocol::QuestionOption {
            label: label.to_owned(),
            description: String::new(),
        }
    }

    fn question_request() -> muxy_protocol::QuestionRequest {
        use muxy_protocol::{Question, QuestionRequest};
        QuestionRequest {
            id: "q1".to_owned(),
            item: None,
            questions: vec![
                Question {
                    header: "Database".to_owned(),
                    text: "Which database?".to_owned(),
                    options: vec![question_option("SQLite"), question_option("Postgres")],
                    multi_select: false,
                    allow_text: true,
                },
                Question {
                    header: "Extras".to_owned(),
                    text: "Which extras?".to_owned(),
                    options: vec![question_option("Tests"), question_option("Docs")],
                    multi_select: true,
                    allow_text: false,
                },
            ],
        }
    }

    /// A reconnecting client sees the question the thread still waits on, and
    /// its choices are what the answer carries.
    #[gpui::test]
    fn a_waiting_question_is_answered_from_its_card(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, cx| {
            let mut open = opened(Vec::new(), None, Vec::new());
            open.info.pending_questions = vec![question_request()];
            view.opened(open);
            view.sync_question(cx);
            assert_eq!(view.transcript.pending_questions().len(), 1);
            assert!(view.question_bar(cx).is_some());

            // Nothing chosen: not sent, and the user is told.
            view.submit_question(cx);
            assert!(view.error.is_some());

            // One of several that exclude each other replaces the choice.
            view.pick_option(0, 0, cx);
            view.pick_option(0, 1, cx);
            // Several may be chosen, and taken back.
            view.pick_option(1, 0, cx);
            view.pick_option(1, 1, cx);
            view.pick_option(1, 0, cx);
            let request = view.transcript.pending_questions()[0].clone();
            let form = view.question.as_ref().unwrap();
            let answers = ThreadView::question_answers(&request, form, cx);
            assert_eq!(answers[0].selected, ["Postgres"]);
            assert_eq!(answers[1].selected, ["Docs"]);
            assert_eq!(answers[0].text, None);

            // Typed text goes with the first part, which allows it; the second
            // takes no text.
            let texts = view.question.as_ref().unwrap().texts().to_vec();
            texts[0].update(cx, |input, cx| input.set_text("  or Mongo ", cx));
            texts[1].update(cx, |input, cx| input.set_text("ignored", cx));
            let form = view.question.as_ref().unwrap();
            let answers = ThreadView::question_answers(&request, form, cx);
            assert_eq!(answers[0].text.as_deref(), Some("or Mongo"));
            assert_eq!(answers[1].text, None);
        });
    }

    /// The card goes when the question is resolved, and the thread no longer
    /// needs the user.
    #[gpui::test]
    fn the_card_goes_once_the_question_is_resolved(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, cx| {
            let mut open = opened(Vec::new(), None, Vec::new());
            open.info.pending_questions = vec![question_request()];
            view.opened(open);
            view.sync_question(cx);
            assert!(view.question.is_some());
            view.take_records(vec![record(
                9,
                ThreadEvent::QuestionResolved(muxy_protocol::QuestionResolvedEvent {
                    id: "q1".to_owned(),
                    answered: true,
                }),
            )]);
            view.sync_question(cx);
            assert!(view.question.is_none());
            assert!(view.question_bar(cx).is_none());
            assert_ne!(view.transcript.state(), Some(AgentState::Blocked));
        });
    }

    fn proposed(seq: u64, item: &str, text: &str) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::PlanProposed(ItemText {
                item: item.into(),
                text: text.into(),
            }),
        )
    }

    fn finished(seq: u64) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        )
    }

    /// Implement turns plan mode off first and then asks for the work, and
    /// is offered only on the latest plan of an idle thread.
    #[gpui::test]
    fn implementing_a_plan_leaves_plan_mode_and_asks_for_the_work(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, cx| {
            let mut open = opened(
                vec![
                    prompt(1, "plan it"),
                    proposed(2, "toolu_1", "# Plan\n\n1. Do it"),
                    finished(3),
                ],
                None,
                Vec::new(),
            );
            open.info.settings = Some(ThreadSettings {
                plan: true,
                ..ThreadSettings::default()
            });
            view.opened(open);
            assert!(matches!(
                view.transcript.entries().last(),
                Some(Entry::Plan(plan)) if plan.text == "# Plan\n\n1. Do it"
            ));
            assert!(view.settings().plan);
            let (session, settings, text) = view.implement_requests().expect("idle with a plan");
            assert_eq!(Some(session), SessionId::new(3));
            assert!(!settings.plan, "plan mode is off before the prompt");
            assert_eq!(text, "Implement the plan.");
            // Nothing else about the thread's settings changes.
            assert_eq!(settings, plan::implementation(&view.settings()));

            // Not connected: nothing changes, and the user is told.
            view.implement_plan(cx);
            assert!(view.error.is_some());
            assert!(view.settings().plan);
            assert!(!view.plan_mode.implementing);

            // A second press while the first is on its way sends nothing;
            // a failure frees the button, and the user is told.
            assert!(view.begin_implementing().is_some());
            assert!(view.implement_requests().is_none());
            assert!(view.begin_implementing().is_none());
            view.implemented(Err::<(), _>("offline"));
            assert!(!view.plan_mode.implementing);
            assert_eq!(view.error.as_deref(), Some("offline"));
            assert!(view.implement_requests().is_some());
            assert!(view.begin_implementing().is_some());
            view.implemented(Ok::<(), &str>(()));
            assert!(!view.plan_mode.implementing);

            // While the agent works there is nothing to implement yet.
            view.take_records(vec![
                prompt(4, "again"),
                record(
                    5,
                    ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
                ),
            ]);
            assert!(view.implement_requests().is_none());
        });
    }

    /// Loading older history moves every entry, and "Saved as" stays on the
    /// plan that was saved.
    #[gpui::test]
    fn a_saved_plan_stays_marked_when_older_history_loads(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            view.opened(opened(
                vec![
                    prompt(10, "plan it"),
                    proposed(11, "toolu_1", "# One"),
                    proposed(12, "toolu_2", "# Two"),
                    finished(13),
                ],
                None,
                Vec::new(),
            ));
            view.saved_plans
                .insert("toolu_2".to_owned(), "plan-toolu_2.md".to_owned());
            view.take_older(ThreadPage {
                records: vec![
                    prompt(1, "old"),
                    record(
                        2,
                        ThreadEvent::TextDelta(ItemText {
                            item: "a".into(),
                            text: "hi".into(),
                        }),
                    ),
                    finished(3),
                ],
                more_before: false,
            });
            let saved: Vec<_> = view
                .transcript
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Plan(plan) => Some((
                        plan.text.as_str(),
                        view.saved_plans.get(&plan.item).map(String::as_str),
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(saved, [("# One", None), ("# Two", Some("plan-toolu_2.md"))]);
        });
    }

    /// The plan toggle is offered only for an agent the server says has plan
    /// mode.
    #[gpui::test]
    fn the_plan_toggle_follows_what_the_agent_supports(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, cx| {
            let without = view.settings_controls(cx).len();
            view.set_plan_supported(true, cx);
            assert_eq!(view.settings_controls(cx).len(), without + 1);
            view.set_plan_supported(false, cx);
            assert_eq!(view.settings_controls(cx).len(), without);
        });
    }

    #[test]
    fn a_saved_plan_gets_a_safe_short_file_name() {
        assert_eq!(plan::file_name("toolu_01ABCdefghij", 4), "plan-Cdefghij.md");
        assert_eq!(plan::file_name("../../etc/x", 4), "plan-etcx.md");
        assert_eq!(plan::file_name("--", 4), "plan-4.md");
    }

    /// A draft keeps the plan choice for its first prompt.
    #[gpui::test]
    fn a_draft_keeps_plan_mode_for_its_first_prompt(cx: &mut TestAppContext) {
        let draft = cx.new(|cx| {
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                ThreadPane::new(AgentProvider::Claude),
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        draft.update(cx, |view, cx| {
            assert!(!view.settings().plan);
            view.change_settings(|settings| settings.plan = true, cx);
            assert!(view.config.plan && view.settings().plan);
        });
    }

    /// What the server says each prompt allows, as the buttons show it.
    fn checkpoint(seq: u64, prompt: u64, files: bool, rewind: bool, fork: bool) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::Checkpoint(muxy_protocol::CheckpointEvent {
                prompt,
                files,
                rewind,
                fork,
            }),
        )
    }

    fn said(seq: u64, item: &str, text: &str) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::Text(ItemText {
                item: item.into(),
                text: text.into(),
            }),
        )
    }

    fn turn_started(seq: u64) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::TurnStarted(muxy_protocol::TurnStartedEvent {}),
        )
    }

    fn turn_finished(seq: u64) -> ThreadRecord {
        record(
            seq,
            ThreadEvent::TurnFinished(TurnFinishedEvent {
                outcome: TurnOutcome::Completed,
            }),
        )
    }

    fn window_view(cx: &mut TestAppContext) -> (Entity<ThreadView>, &mut gpui::VisualTestContext) {
        cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Claude);
            config.session = SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/tmp"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        })
    }

    /// An idle thread of two turns: the first allows everything and ended
    /// cleanly, the second has no copy of the files and did not end cleanly.
    fn two_turns() -> ThreadOpened {
        let mut opened = opened(
            vec![
                prompt(1, "one"),
                checkpoint(2, 1, true, true, false),
                turn_started(3),
                said(4, "a", "the answer"),
                said(5, "b", "and a last word"),
                checkpoint(6, 1, true, true, true),
                turn_finished(7),
                prompt(8, "two"),
                checkpoint(9, 8, false, true, false),
                turn_started(10),
                said(11, "c", "interrupted"),
                record(
                    12,
                    ThreadEvent::TurnFinished(TurnFinishedEvent {
                        outcome: TurnOutcome::Interrupted,
                    }),
                ),
            ],
            None,
            Vec::new(),
        );
        opened.info.state = AgentState::Idle;
        opened
    }

    /// Entries of `two_turns`: 0 prompt, 1 and 2 replies, 3 prompt, 4 reply, 5
    /// the notice that the second turn was stopped.
    #[gpui::test]
    fn the_buttons_follow_what_the_server_says_each_prompt_allows(cx: &mut TestAppContext) {
        use rewind::Offers;
        let view = view(cx);
        view.update(cx, |view, _| {
            view.opened(two_turns());
            assert_eq!(view.transcript.entries().len(), 6);
            let offers = |view: &ThreadView| -> Vec<Offers> {
                (0..6).map(|entry| view.offers(entry)).collect()
            };
            let none = Offers::default();
            let all = Offers {
                edit: true,
                revert: true,
                fork: false,
            };
            let fork = Offers { fork: true, ..none };
            // Edit and revert on a prompt with saved files; fork only on a
            // turn's last reply, and only when the turn ended cleanly. The
            // second prompt has no saved files: no revert.
            assert_eq!(
                offers(view),
                [all, none, fork, Offers { edit: true, ..none }, none, none]
            );

            // While the agent works nothing is offered, not even the buttons
            // of earlier turns.
            view.take_records(vec![prompt(13, "three"), turn_started(14)]);
            assert!(offers(view).iter().all(|offered| *offered == none));
            view.take_records(vec![turn_finished(15)]);
            assert_eq!(offers(view)[0], all);

            // A terminal that has the conversation changes it behind the
            // thread's back.
            view.take_records(vec![record(
                16,
                ThreadEvent::HandedOff(muxy_protocol::HandedOffEvent {
                    terminal: SessionId::new(8),
                }),
            )]);
            assert!(offers(view).iter().all(|offered| *offered == none));
        });
    }

    #[gpui::test]
    fn a_thread_whose_server_sends_no_checkpoints_offers_nothing(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            let mut old = opened(
                vec![prompt(1, "one"), said(2, "a", "answer"), turn_finished(3)],
                None,
                Vec::new(),
            );
            old.info.state = AgentState::Idle;
            view.opened(old);
            for entry in 0..2 {
                assert_eq!(view.offers(entry), rewind::Offers::default());
            }
        });
    }

    #[gpui::test]
    fn editing_puts_the_prompt_in_the_message_box_until_it_is_cancelled(cx: &mut TestAppContext) {
        let (view, cx) = window_view(cx);
        view.update_in(cx, |view, window, cx| {
            view.opened(two_turns());
            view.start_edit(0, window, cx);
            assert_eq!(view.input.read(cx).text(), "one");
            assert_eq!(
                view.rewinding,
                Some(rewind::Rewinding {
                    prompt: 1,
                    mode: rewind::Mode::Edit,
                    files: false,
                    saved: true,
                })
            );
            // The files are restored only when asked for, and only where
            // they were saved.
            view.toggle_restore_files(cx);
            assert_eq!(view.rewinding.map(|r| r.files), Some(true));
            view.cancel_rewinding(cx);
            assert_eq!(view.rewinding, None);
            assert_eq!(view.input.read(cx).text(), "");

            // The second prompt has no saved files to offer.
            view.start_edit(3, window, cx);
            assert_eq!(view.rewinding.map(|r| r.saved), Some(false));
            view.toggle_restore_files(cx);
            assert_eq!(view.rewinding.map(|r| r.files), Some(false));
            view.cancel_rewinding(cx);

            // A reply offers no edit, and a prompt without a revert button
            // can't be reverted to.
            view.start_edit(1, window, cx);
            view.start_revert(3, cx);
            assert_eq!(view.rewinding, None);
            view.start_revert(0, cx);
            assert_eq!(
                view.rewinding.map(|r| (r.mode, r.files)),
                Some((rewind::Mode::Revert, true))
            );
        });
    }

    /// The rewind's record takes everything from the prompt on out of the
    /// conversation, however the records arrive.
    #[gpui::test]
    fn a_rewind_hides_what_it_went_back_over(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            view.opened(two_turns());
            view.rewinding = Some(rewind::Rewinding {
                prompt: 8,
                mode: rewind::Mode::Revert,
                files: true,
                saved: true,
            });
            view.take_records(vec![
                record(
                    13,
                    ThreadEvent::Rewound(muxy_protocol::RewoundEvent {
                        to: 8,
                        files: false,
                        saved: None,
                        not_restored: Vec::new(),
                    }),
                ),
                prompt(14, "two, edited"),
                checkpoint(15, 14, false, true, false),
            ]);
            let shown: Vec<&Entry> = view.transcript.entries().iter().collect();
            assert_eq!(
                shown,
                [
                    &Entry::Prompt("one".into()),
                    &Entry::Reply("the answer".into()),
                    &Entry::Reply("and a last word".into()),
                    &Entry::Notice(Tone::Info, "Went back to an earlier message".into()),
                    &Entry::Prompt("two, edited".into()),
                ]
            );
            assert_eq!(view.rewinding, None);
            // The hidden prompt can't be gone back to any more; the earlier
            // one still can, and the edited one is offered what the server says.
            assert_eq!(view.transcript.checkpoint(8), None);
            assert!(view.transcript.checkpoint(1).is_some());
            assert!(view.transcript.checkpoint(14).is_some());
            // Opening the thread again reads the same records the same way.
            view.opened(opened(view.records.clone(), None, Vec::new()));
            assert_eq!(view.transcript.entries().len(), 5);
            // Every record is kept: hiding is not deleting.
            assert_eq!(view.records.len(), 15);
        });
    }

    /// The notice of the latest go back that restored files offers to put
    /// them back, and only while the thread is idle.
    #[gpui::test]
    fn a_restore_can_be_undone_from_its_notice(cx: &mut TestAppContext) {
        let view = view(cx);
        view.update(cx, |view, _| {
            view.opened(two_turns());
            view.take_records(vec![record(
                13,
                ThreadEvent::Rewound(muxy_protocol::RewoundEvent {
                    to: 8,
                    files: true,
                    saved: Some("refs/atur/threads/1/before-revert-1-5".into()),
                    not_restored: vec!["logs".into()],
                }),
            )]);
            let notice = view.transcript.entries().len() - 1;
            assert_eq!(
                view.transcript.entries()[notice],
                Entry::Notice(
                    Tone::Info,
                    "Went back to an earlier message. Files restored; your files from before are saved first. Left as they are, to keep files Atur can't bring back: logs".into()
                )
            );
            assert_eq!(
                view.transcript.undoable(notice),
                Some("refs/atur/threads/1/before-revert-1-5")
            );
            assert!(view.offers_undo(notice));
            assert!(!view.offers_undo(0));
            // A go back that kept the files replaces what Undo would do.
            view.take_records(vec![record(
                14,
                ThreadEvent::Rewound(muxy_protocol::RewoundEvent {
                    to: 1,
                    files: false,
                    saved: None,
                    not_restored: Vec::new(),
                }),
            )]);
            assert!(
                (0..view.transcript.entries().len()).all(|entry| !view.offers_undo(entry))
            );
        });
    }

    #[test]
    fn long_text_is_cut_to_its_first_or_last_lines() {
        assert_eq!(first_lines("a\nb\nc", 2), ("a\nb", 1));
        assert_eq!(first_lines("a\nb", 5), ("a\nb", 0));
        assert_eq!(last_lines("a\nb\nc\n", 2), ("b\nc", 1));
        assert_eq!(last_lines("a", 2), ("a", 0));
    }
}
