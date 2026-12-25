//! The header of a thread that started: its title, which a double-click
//! renames, its branch, the editors that open its folder, the Git actions
//! and the diff panel. The less important items fold into a menu when the
//! pane is narrow.

use gpui::{
    Anchor, AnyElement, AppContext, ClickEvent, Context, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};
use muxy_protocol::{AgentState, MAX_THREAD_TITLE, is_invisible_format};
use muxy_ui::components::{ButtonInteraction, IconGlyph};
use muxy_ui::icon::Icon;
use muxy_ui::text_input::{InputEvent, TextInput};
use muxy_ui::tr;
use std::fmt::Write;
use std::rc::Rc;

use super::draft::MenuRow;
use super::draft_actions::DraftMenu;
use super::{Phase, ThreadView, ThreadViewEvent, agent_icon, meter};

/// Panes at least this wide (at normal size) show everything in the header.
const FULL_FROM: f32 = 980.0;
/// Panes at least this wide keep the open-in button and the link; narrower
/// ones fold them into the menu.
const COMPACT_FROM: f32 = 680.0;

/// How much of the header the pane's width leaves room for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Fit {
    /// Everything, with the project's name and the token count.
    Full,
    /// Without the project, the automation and the token count; "Open in" is
    /// an icon, and "Open in Terminal" is in the menu.
    Compact,
    /// Also without the link and "Open in": they are in the menu.
    Narrow,
}

impl Fit {
    /// For a pane `width` points wide (0 before it was drawn) at the text
    /// size scale `scale`. Until the pane is measured the least shows, which
    /// never overflows.
    pub(super) fn of(width: f32, scale: f32) -> Self {
        if width <= 0.0 {
            return Self::Narrow;
        }
        let normal = width / scale.max(0.1);
        if normal >= FULL_FROM {
            Self::Full
        } else if normal >= COMPACT_FROM {
            Self::Compact
        } else {
            Self::Narrow
        }
    }
}

/// The text field a title is edited in.
pub(super) struct Rename {
    pub(super) input: Entity<TextInput>,
    _subscription: Subscription,
}

/// A title as typed, ready to send: blanks around it cut, control characters
/// (a pasted line break) as spaces, bidirectional and zero-width characters
/// dropped, at most [`MAX_THREAD_TITLE`] bytes. `None`
/// when nothing is left.
pub(super) fn normalized_title(text: &str) -> Option<String> {
    let mut title: String = text
        .chars()
        .filter(|c| !is_invisible_format(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned();
    if title.len() > MAX_THREAD_TITLE {
        let mut end = MAX_THREAD_TITLE;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title.truncate(end);
        title.truncate(title.trim_end().len());
    }
    (!title.is_empty()).then_some(title)
}

/// Hosts whose compare pages this knows how to reach.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Forge {
    GitHub,
    GitLab,
}

fn host_chars(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn path_segment(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The host and the repository path of a remote URL, in the forms Git
/// takes: `https://host/owner/repo.git`, `ssh://git@host:22/owner/repo`,
/// `git@host:owner/repo.git`. A user name or port is dropped.
fn split_remote(remote: &str) -> Option<(String, Vec<String>)> {
    let remote = remote.trim();
    if remote.is_empty()
        || remote.starts_with('-')
        || remote.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let (authority, path) = if let Some((scheme, rest)) = remote.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        rest.split_once('/')?
    } else {
        remote.split_once(':')?
    };
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    if !host_chars(&host) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<String> = path.split('/').map(str::to_owned).collect();
    segments
        .iter()
        .all(|segment| path_segment(segment))
        .then_some((host, segments))
}

/// Escapes `text` for a URL, leaving `/` alone when `keep_slash`.
fn percent_encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (keep_slash && byte == b'/')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The page on the host of `remote` that starts a pull request (a merge
/// request on GitLab) for `branch`, or `None` when the remote or the host
/// isn't recognized. No program is run and nothing is asked of the host.
pub(crate) fn compare_url(remote: &str, branch: &str) -> Option<String> {
    let (host, segments) = split_remote(remote)?;
    if branch.is_empty() || branch.chars().any(char::is_control) {
        return None;
    }
    // Enterprise hosts (`github.example.com`) are matched by prefix, so a
    // lookalike such as `github.com.evil.com` passes too; the remote is the
    // user's own configuration, so that is accepted.
    let forge = if host == "github.com" || host.starts_with("github.") {
        Forge::GitHub
    } else if host == "gitlab.com" || host.starts_with("gitlab.") {
        Forge::GitLab
    } else {
        return None;
    };
    let path = segments.join("/");
    match forge {
        Forge::GitHub if segments.len() == 2 => Some(format!(
            "https://{host}/{path}/compare/{}?expand=1",
            percent_encode(branch, true)
        )),
        Forge::GitLab if segments.len() >= 2 => Some(format!(
            "https://{host}/{path}/-/merge_requests/new?merge_request%5Bsource_branch%5D={}",
            percent_encode(branch, false)
        )),
        _ => None,
    }
}

impl ThreadView {
    /// Why the branch can't be switched now, or `None`: a branch change
    /// under an agent that is working would pull files out from under it.
    pub(super) fn branch_switch_blocker(&self) -> Option<SharedString> {
        (!self.is_draft() && matches!(self.state(), AgentState::Working | AgentState::Blocked))
            .then(|| tr!("Wait for the agent to finish, or stop it"))
    }

    /// The compare page for the thread's branch, when the remote is one
    /// this knows.
    pub(super) fn create_pr_url(&self) -> Option<String> {
        let branch = self.place.as_ref()?.branch.as_deref()?;
        let remote = self.repo_state()?.remote_url.as_deref()?;
        compare_url(remote, branch)
    }

    fn open_create_pr(&mut self, cx: &mut Context<Self>) {
        self.draft.menu = None;
        if let Some(url) = self.create_pr_url() {
            cx.emit(ThreadViewEvent::OpenLink(url));
        }
        cx.notify();
    }

    pub(super) fn fit(&self) -> Fit {
        Fit::of(self.diff_panel_width(), f32::from(self.metrics.scaled(1.0)))
    }

    // --- Renaming ---

    /// Turns the title into a field, filled with the current title.
    pub(super) fn begin_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.renaming.is_some() || self.config.session.is_none() {
            return;
        }
        self.draft.menu = None;
        let title = self.title();
        let input = self.draft_input(muxy_ui::l10n::tr_key!("Thread title"), cx);
        input.update(cx, |input, cx| {
            input.set_text(title, cx);
            input.select_all_text(cx);
        });
        let subscription = cx.subscribe(&input, |view: &mut Self, _, event, cx| match event {
            InputEvent::Submitted => view.finish_rename(cx),
            InputEvent::Cancelled => view.cancel_rename(cx),
            InputEvent::Changed => {}
        });
        input.focus_handle(cx).focus(window, cx);
        self.renaming = Some(Rename {
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            cx.notify();
        }
    }

    /// Sends the typed title; the thread's records bring it back to every
    /// client. An empty or unchanged title is the same as cancelling.
    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = self.renaming.take() else {
            return;
        };
        cx.notify();
        let typed = rename.input.read(cx).text().to_owned();
        let (Some(title), Some(session)) = (normalized_title(&typed), self.config.session) else {
            return;
        };
        if title == self.title() {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.error = Some(tr!("Not connected to the server yet.").to_string());
            return;
        };
        let task = cx.background_spawn(async move { client.rename_thread(session, title) });
        Self::report(task, cx);
    }

    // --- The header ---

    /// The header, and under it what the last Git action said.
    pub(super) fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .child(self.header_row(cx))
            .children(self.git_notice(cx))
            .into_any_element()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "One row of the header, read left to right"
    )]
    fn header_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let state = self.state();
        let fit = self.fit();
        let open = matches!(self.phase, Phase::Open);
        let status = match (&self.phase, state) {
            (Phase::Draft, _) => tr!("New thread"),
            (Phase::Connecting, _) => tr!("Connecting…"),
            (Phase::Closed(_) | Phase::Failed(_), _) => tr!("Disconnected"),
            (Phase::Open, AgentState::Working) => tr!("Working…"),
            (Phase::Open, AgentState::Blocked)
                if !self.transcript.pending_questions().is_empty() =>
            {
                tr!("Waiting for your answer")
            }
            (Phase::Open, AgentState::Blocked) => tr!("Waiting for approval"),
            (Phase::Open, AgentState::Done) if self.transcript.failed() => tr!("Failed"),
            (Phase::Open, _) if self.background().is_some() => tr!("Running in the background"),
            (Phase::Open, AgentState::Done) => tr!("Done"),
            (Phase::Open, _) => tr!("Idle"),
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .h(metrics.header_height())
            .px(metrics.spacing7())
            .border_b_1()
            .border_color(theme.border)
            .child(agent_icon(self.config.agent, metrics.icon_lg(), theme.fg))
            .child(self.title_element(cx))
            .when(fit == Fit::Full, |row| {
                row.when_some(self.place_chip(), ParentElement::child)
                    .when_some(self.origin_chip(cx), ParentElement::child)
            })
            .children(self.family_chips(cx))
            .children(self.pull_request_chips(fit, cx))
            .when(fit != Fit::Narrow, |row| {
                row.when_some(self.link_chip(cx), ParentElement::child)
            })
            .when(fit == Fit::Full, |row| {
                row.when_some(
                    self.transcript
                        .usage()
                        .filter(|usage| meter::Meter::of(usage).is_none()),
                    |row, usage| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(metrics.font_caption())
                                .text_color(theme.fg_dim)
                                .child(tr!(
                                    "%lld tokens",
                                    i64::try_from(
                                        usage.input_tokens.saturating_add(usage.output_tokens)
                                    )
                                    .unwrap_or(i64::MAX)
                                )),
                        )
                    },
                )
            })
            .child(self.branch_chip(cx))
            .when(fit != Fit::Narrow, |row| {
                row.children(self.open_in_button(fit == Fit::Compact, cx))
            })
            .children(self.git_button(cx))
            .child(
                div()
                    .flex_none()
                    .px(metrics.spacing4())
                    .py(metrics.spacing1())
                    .rounded_full()
                    .bg(theme.surface)
                    .text_size(metrics.font_caption())
                    .text_color(
                        if open && state == AgentState::Done && self.transcript.failed() {
                            theme.danger
                        } else {
                            theme.fg_muted
                        },
                    )
                    .child(status),
            )
            .child(self.diff_toggle(cx))
            .when(
                open && self.terminal().is_none() && fit == Fit::Full,
                |row| row.child(self.terminal_button(cx)),
            )
            .when(open, |row| row.child(self.more_button(cx)))
            .into_any_element()
    }

    /// The title: text that a double-click turns into a field.
    fn title_element(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        if let Some(rename) = &self.renaming {
            return div()
                .id("thread-title-field")
                .debug_selector(|| "thread-title-field".into())
                .flex_1()
                .min_w(px(0.0))
                .px(metrics.spacing4())
                .py(metrics.spacing1())
                .rounded(metrics.radius_md())
                .border_1()
                .border_color(theme.accent)
                .text_size(metrics.font_emphasis())
                .child(rename.input.clone())
                .into_any_element();
        }
        div()
            .id("thread-title")
            .debug_selector(|| "thread-title".into())
            .flex_1()
            .min_w(px(0.0))
            .truncate()
            .text_size(metrics.font_emphasis())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg)
            .on_click(cx.listener(|view, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    view.begin_rename(window, cx);
                }
            }))
            .child(SharedString::from(self.title()))
            .into_any_element()
    }

    /// A header button: an icon and, optionally, a label.
    #[allow(
        clippy::too_many_arguments,
        reason = "One button: what it shows, says and does"
    )]
    pub(super) fn header_button(
        &self,
        id: &'static str,
        icon: Icon,
        label: Option<SharedString>,
        tip: SharedString,
        active: bool,
        enabled: bool,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let this = cx.entity().downgrade();
        div()
            .id(id)
            .debug_selector(|| id.into())
            .flex_none()
            .h(metrics.control_medium())
            .px(metrics.spacing4())
            .flex()
            .items_center()
            .gap(metrics.spacing3())
            .rounded(metrics.radius_sm())
            .text_size(metrics.font_footnote())
            .text_color(if active { theme.fg } else { theme.fg_muted })
            .when(active, |button| button.bg(theme.accent_soft))
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|hover| hover.bg(theme.hover))
                    .button_interaction(move |_, window, cx| {
                        let _ = this.update(cx, |view, cx| on_click(view, window, cx));
                    })
            })
            .when(!enabled, |button| button.opacity(0.5))
            .tooltip(self.tooltip_for(tip))
            .child(IconGlyph::new(icon, metrics.icon_md(), theme.fg_muted))
            .children(label.map(|label| div().max_w(metrics.scaled(160.0)).truncate().child(label)))
    }

    /// `button` with `panel` floating under it while `menu` is open.
    pub(super) fn menu_around(
        &self,
        menu: DraftMenu,
        button: AnyElement,
        panel: super::draft::MenuPanel,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut wrapper = div().relative().flex_none().child(button);
        if self.draft.menu == Some(menu) {
            wrapper =
                wrapper.child(self.draft_popover(panel(self, cx), (Anchor::TopLeft, px(0.0))));
        }
        wrapper.into_any_element()
    }

    /// The current branch. With the repository listed, and the agent idle,
    /// it opens the branch menu; while the agent works it says why not.
    fn branch_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(branch) = self.place.as_ref().and_then(|place| place.branch.clone()) else {
            return div().into_any_element();
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        let blocker = self.branch_switch_blocker();
        if self.repo_state().is_some() && blocker.is_none() {
            return self.draft_pill(
                DraftMenu::Branch,
                Some(Icon::GitBranch),
                SharedString::from(branch),
                Self::branch_menu,
                (Anchor::TopLeft, px(0.0)),
                cx,
            );
        }
        let tip = blocker.unwrap_or_else(|| {
            SharedString::from(
                self.place
                    .as_ref()
                    .map_or_default(|place| place.folder.clone()),
            )
        });
        div()
            .id("thread-branch")
            .debug_selector(|| "thread-branch".into())
            .flex_shrink_1()
            .min_w(px(0.0))
            .h(metrics.control_small())
            .px(metrics.spacing4())
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .text_size(metrics.font_footnote())
            .text_color(theme.fg_dim)
            .tooltip(self.tooltip_for(tip))
            .child(IconGlyph::new(
                Icon::GitBranch,
                metrics.icon_xs(),
                theme.fg_dim,
            ))
            .child(
                div()
                    .max_w(metrics.scaled(180.0))
                    .truncate()
                    .child(SharedString::from(branch)),
            )
            .into_any_element()
    }

    /// "Open in `<editor>`" for the thread's folder (its worktree, when it
    /// has one), with a menu of the other editors.
    fn open_in_button(&self, icon_only: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let draft = self.draft_place()?;
        let chosen = draft.chosen_opener()?;
        let (id, name) = (chosen.id.clone(), chosen.name.clone());
        let many = draft.openers.len() > 1;
        let main = self.header_button(
            "thread-open-in",
            Icon::ExternalLink,
            (!icon_only).then(|| SharedString::from(name.clone())),
            tr!("Open in %@", &name),
            false,
            true,
            move |_, _, cx| cx.emit(ThreadViewEvent::OpenIn(id.clone())),
            cx,
        );
        if !many {
            return Some(main.into_any_element());
        }
        let theme = &self.theme;
        let metrics = &self.metrics;
        let open = self.draft.menu == Some(DraftMenu::Opener);
        let chevron = div()
            .id("thread-open-in-menu")
            .debug_selector(|| "thread-open-in-menu".into())
            .flex_none()
            .h(metrics.control_medium())
            .w(metrics.control_small())
            .flex()
            .items_center()
            .justify_center()
            .rounded(metrics.radius_sm())
            .cursor_pointer()
            .when(open, |chevron| chevron.bg(theme.hover))
            .hover(|hover| hover.bg(theme.hover))
            .on_click(cx.listener(|view, _, _, cx| view.toggle_draft_menu(DraftMenu::Opener, cx)))
            .child(IconGlyph::new(
                Icon::ChevronDown,
                metrics.icon_xs(),
                theme.fg_muted,
            ))
            .into_any_element();
        let split = div()
            .flex()
            .flex_none()
            .items_center()
            .child(main)
            .child(self.menu_around(DraftMenu::Opener, chevron, Self::opener_menu, cx))
            .into_any_element();
        Some(split)
    }

    /// Commit, push and create a pull request; the commit message form
    /// floats under it while one is being written.
    fn git_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.is_draft() || (self.commit_menu_rows().is_empty() && self.create_pr_url().is_none())
        {
            return None;
        }
        let working = self.draft.working;
        let button = self
            .header_button(
                "thread-git",
                Icon::GitMerge,
                working.then(|| tr!("Working…")),
                tr!("Commit, push and create a pull request"),
                self.draft.menu == Some(DraftMenu::Git) || self.draft.commit.is_some(),
                true,
                |view, _, cx| view.toggle_draft_menu(DraftMenu::Git, cx),
                cx,
            )
            .into_any_element();
        let mut wrapper = self.menu_around(DraftMenu::Git, button, Self::git_menu, cx);
        if let Some(form) = &self.draft.commit
            && self.draft.menu != Some(DraftMenu::Git)
        {
            let panel = self.commit_popover(form.mode, &form.input, cx);
            wrapper = div()
                .relative()
                .flex_none()
                .child(wrapper)
                .child(self.draft_popover(panel, (Anchor::TopLeft, px(0.0))))
                .into_any_element();
        }
        Some(wrapper)
    }

    fn commit_popover(
        &self,
        mode: super::draft_actions::CommitMode,
        input: &Entity<TextInput>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id("thread-commit-popover")
            .debug_selector(|| "thread-commit-popover".into())
            .occlude()
            .w(metrics.scaled(320.0))
            .max_w_full()
            .pt(metrics.spacing4())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .shadow_lg()
            .child(self.commit_form(mode, input, cx))
            .into_any_element()
    }

    /// The Git menu: commit, push, and the pull request's page.
    fn git_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = self.commit_menu_rows();
        if self.create_pr_url().is_some() {
            rows.push(MenuRow {
                label: tr!("Create PR"),
                detail: None,
                icon: Some(Icon::GitPullRequest),
                checked: false,
                enabled: true,
                action: Rc::new(|view, _, cx| view.open_create_pr(cx)),
            });
        }
        self.draft_menu_panel("thread-git", rows, None, cx)
    }

    /// The diff panel's button, with the number of files changed when Git
    /// has listed them.
    fn diff_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.diff_panel.open;
        let changed = self
            .place
            .as_ref()
            .and_then(|place| place.changes)
            .map(|changes| changes.files);
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex_none()
            .flex()
            .items_center()
            .child(self.icon_button(
                "thread-diff-toggle",
                Icon::PanelRight,
                open,
                if open {
                    tr!("Hide the diff panel")
                } else {
                    tr!("Show the diff panel")
                },
                Self::toggle_diff_panel,
                cx,
            ))
            .when_some(changed, |row, files| {
                row.child(
                    div()
                        .id("thread-diff-count")
                        .debug_selector(|| "thread-diff-count".into())
                        .mr(metrics.spacing2())
                        .text_size(metrics.font_caption())
                        .text_color(theme.fg_muted)
                        .tooltip(self.tooltip_for(tr!("%lld files", super::count(files))))
                        .child(SharedString::from(files.to_string())),
                )
            })
            .into_any_element()
    }

    fn more_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let button = self
            .header_button(
                "thread-more",
                Icon::Ellipsis,
                None,
                tr!("More"),
                self.draft.menu == Some(DraftMenu::More),
                true,
                |view, _, cx| view.toggle_draft_menu(DraftMenu::More, cx),
                cx,
            )
            .into_any_element();
        self.menu_around(DraftMenu::More, button, Self::more_menu, cx)
    }

    /// Rename, and what the header's width folded away.
    fn more_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let fit = self.fit();
        let mut rows = vec![MenuRow {
            label: tr!("Rename"),
            detail: Some(tr!("Double-click the title")),
            icon: Some(Icon::Pencil),
            checked: false,
            enabled: self.config.session.is_some(),
            action: Rc::new(ThreadView::begin_rename),
        }];
        if fit == Fit::Narrow
            && let Some(draft) = self.draft_place()
            && let Some(chosen) = draft.chosen_opener()
        {
            let id = chosen.id.clone();
            rows.push(MenuRow {
                label: tr!("Open in %@", &chosen.name),
                detail: None,
                icon: Some(Icon::ExternalLink),
                checked: false,
                enabled: true,
                action: Rc::new(move |view, _, cx| {
                    view.close_draft_menu(cx);
                    cx.emit(ThreadViewEvent::OpenIn(id.clone()));
                }),
            });
        }
        if fit == Fit::Narrow
            && let Some(link) = self.thread_link()
        {
            let (label, url) = (link.label.clone(), link.url.clone());
            rows.push(MenuRow {
                label: SharedString::from(label),
                detail: None,
                icon: Some(Icon::ExternalLink),
                checked: false,
                enabled: true,
                action: Rc::new(move |view, _, cx| {
                    view.close_draft_menu(cx);
                    cx.emit(ThreadViewEvent::OpenLink(url.clone()));
                }),
            });
        }
        if fit != Fit::Full && self.terminal().is_none() {
            let blocker = self.terminal_blocker();
            rows.push(MenuRow {
                label: tr!("Open in Terminal"),
                detail: blocker.clone(),
                icon: Some(Icon::Terminal),
                checked: false,
                enabled: blocker.is_none() && self.busy.is_none(),
                action: Rc::new(|view, _, cx| {
                    view.close_draft_menu(cx);
                    view.open_in_terminal(cx);
                }),
            });
        }
        self.draft_menu_panel("thread-more", rows, None, cx)
    }

    /// What the last commit, push or branch change said, under the header,
    /// until dismissed.
    fn git_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.draft.commit.is_some() {
            return None;
        }
        let (message, failed) = self.draft_message()?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        Some(
            div()
                .id("thread-git-notice")
                .debug_selector(|| "thread-git-notice".into())
                .flex_none()
                .flex()
                .items_center()
                .gap(metrics.spacing4())
                .px(metrics.spacing7())
                .py(metrics.spacing2())
                .border_b_1()
                .border_color(theme.border)
                .text_size(metrics.font_footnote())
                .text_color(if failed { theme.danger } else { theme.fg_muted })
                .child(div().flex_1().min_w(px(0.0)).truncate().child(message))
                .child(
                    div()
                        .id("thread-git-notice-dismiss")
                        .debug_selector(|| "thread-git-notice-dismiss".into())
                        .flex_none()
                        .cursor_pointer()
                        .p(metrics.spacing1())
                        .rounded(metrics.radius_sm())
                        .hover(|hover| hover.bg(theme.hover))
                        .tooltip(self.tooltip_for(tr!("Dismiss")))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.draft.notice = None;
                            view.draft.failure = None;
                            cx.notify();
                        }))
                        .child(IconGlyph::new(Icon::X, metrics.icon_xs(), theme.fg_muted)),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_remotes_of_every_form_give_the_same_compare_page() {
        let page = Some("https://github.com/acme/atur/compare/feature/login?expand=1".to_owned());
        for remote in [
            "git@github.com:acme/atur.git",
            "git@github.com:acme/atur",
            "https://github.com/acme/atur.git",
            "https://github.com/acme/atur/",
            "https://user:token@github.com/acme/atur.git",
            "ssh://git@github.com/acme/atur.git",
            "ssh://git@github.com:22/acme/atur.git",
            "git://github.com/acme/atur.git",
            "HTTPS://GitHub.com/acme/atur.git",
            "  git@github.com:acme/atur.git\n",
        ] {
            assert_eq!(compare_url(remote, "feature/login"), page, "{remote:?}");
        }
        // Enterprise hosts are GitHub's too.
        assert_eq!(
            compare_url("git@github.corp.example:acme/atur.git", "main"),
            Some("https://github.corp.example/acme/atur/compare/main?expand=1".to_owned())
        );
    }

    #[test]
    fn gitlab_remotes_start_a_merge_request_for_the_branch() {
        assert_eq!(
            compare_url("git@gitlab.com:group/sub/atur.git", "fix/a b"),
            Some(
                "https://gitlab.com/group/sub/atur/-/merge_requests/new?merge_request%5Bsource_branch%5D=fix%2Fa%20b"
                    .to_owned()
            )
        );
        assert_eq!(compare_url("https://gitlab.com/atur.git", "main"), None);
    }

    #[test]
    fn unknown_hosts_and_odd_remotes_have_no_compare_page() {
        for remote in [
            "git@git.example.org:acme/atur.git",
            "https://bitbucket.org/acme/atur.git",
            "https://notgithub.com/acme/atur.git",
            "https://github.com/acme",
            "https://github.com/acme/atur/extra",
            "https://github.com/acme/../atur",
            "file:///srv/git/atur.git",
            "/srv/git/atur.git",
            "../atur",
            "",
            "-oProxyCommand=x",
            "git@github.com:acme/at ur.git",
            "git@github.com:acme/atur;rm.git",
        ] {
            assert_eq!(compare_url(remote, "main"), None, "{remote:?}");
        }
        // No branch (a detached HEAD) has no page either.
        assert_eq!(compare_url("git@github.com:acme/atur.git", ""), None);
        assert_eq!(compare_url("git@github.com:acme/atur.git", "a\nb"), None);
    }

    #[test]
    fn a_branch_name_cannot_break_out_of_the_compare_url() {
        assert_eq!(
            compare_url("git@github.com:acme/atur.git", "x?y=1#z"),
            Some("https://github.com/acme/atur/compare/x%3Fy%3D1%23z?expand=1".to_owned())
        );
    }

    #[test]
    fn a_typed_title_is_trimmed_cut_and_never_empty() {
        assert_eq!(normalized_title("  Fix login \n"), Some("Fix login".into()));
        assert_eq!(normalized_title("two\nlines"), Some("two lines".into()));
        assert_eq!(normalized_title(" \t "), None);
        assert_eq!(
            normalized_title("a\u{202E}b\u{200B}c\u{2066}d\u{FEFF}"),
            Some("abcd".into())
        );
        assert_eq!(normalized_title("\u{200B}\u{202E}"), None);
        let long = "é".repeat(MAX_THREAD_TITLE);
        let cut = normalized_title(&long).expect("title");
        assert!(cut.len() <= MAX_THREAD_TITLE, "{}", cut.len());
        assert!(cut.chars().all(|c| c == 'é'));
        // What is sent always passes the protocol's check.
        let request = muxy_protocol::AgentRequest::SetTitle {
            session: muxy_protocol::SessionId::new(1).expect("session"),
            title: cut,
        };
        assert_eq!(request.validate(), Ok(()));
    }

    #[test]
    fn the_header_folds_items_as_the_pane_narrows_at_any_text_size() {
        assert_eq!(Fit::of(0.0, 1.0), Fit::Narrow, "before the first draw");
        assert_eq!(Fit::of(1400.0, 1.0), Fit::Full);
        assert_eq!(Fit::of(800.0, 1.0), Fit::Compact);
        assert_eq!(Fit::of(500.0, 1.0), Fit::Narrow);
        // Larger text takes more room for the same points.
        assert_eq!(Fit::of(1400.0, 1.5), Fit::Compact);
        assert_eq!(Fit::of(1400.0, 2.5), Fit::Narrow);
    }
}
