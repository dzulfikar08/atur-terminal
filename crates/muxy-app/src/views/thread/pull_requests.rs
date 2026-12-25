//! The pull requests of a thread in its header: a chip each with its number,
//! state, checks and review, and a panel with the checks, Open on GitHub,
//! Watch and Merge. The server reads GitHub with its own `gh`; the view asks
//! it again when it says (sooner while checks run), and nothing is computed
//! while drawing.

use std::time::Duration;

use gpui::{
    AnyElement, AppContext, Context, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, div, prelude::FluentBuilder, px,
};
use muxy_client::ClientError;
use muxy_protocol::{
    CheckState, ErrorCode, GitMergeMethod, OperationId, PullRequestCall, PullRequestCheck,
    PullRequestMerge, PullRequestProblem, PullRequestRef, PullRequestState, PullRequestStatus,
    ReviewDecision, ThreadPullRequest, ThreadPullRequests,
};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::theme::Theme;
use muxy_ui::tr;

use super::draft_actions::DraftMenu;
use super::header::Fit;
use super::{ThreadView, ThreadViewEvent};

/// When the server gave no time to ask again.
const AGAIN: Duration = Duration::from_secs(90);
/// The most checks the panel lists; the rest are counted.
const LISTED_CHECKS: usize = 40;
/// The checks the panel's list shows before it scrolls, and the height of one
/// row; half a row more shows, so the list looks scrollable.
const CHECK_ROWS: usize = 8;
const CHECK_ROW: f32 = 22.0;
const CHECK_ROWS_SHOWN: f32 = 8.5;

/// What the view knows of the thread's pull requests.
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "the view's own flags")]
pub(super) struct Pulls {
    reply: Option<ThreadPullRequests>,
    /// The server doesn't know pull requests: nothing shows.
    unsupported: bool,
    /// A read is under way.
    loading: bool,
    /// Counts reads, so only the latest one's answer is taken.
    asking: u64,
    /// Asks again when the server said to.
    again: Option<Task<()>>,
    /// The pull request whose panel is open.
    open: Option<PullRequestRef>,
    /// Merge… was pressed: the methods are offered.
    choosing: bool,
    /// The merge the user chose, waiting for their confirmation.
    confirm: Option<Confirm>,
    /// A merge, link or watch change is under way.
    busy: bool,
    /// What the last action said, and whether it failed.
    notice: Option<(String, bool)>,
}

/// A merge as the user saw it when they chose it: the method, the head and
/// base it is for, and the operation that makes asking again safe.
#[derive(Clone)]
struct Confirm {
    method: GitMergeMethod,
    head: String,
    base: String,
    operation: OperationId,
}

/// What the merge button says about merging now.
#[derive(Debug, PartialEq)]
enum Readiness {
    Ready,
    /// Possible, but the confirmation warns.
    Careful(SharedString),
    /// Not possible, and why.
    Blocked(SharedString),
}

/// Whether merging is advisable: nothing in the way, something the
/// confirmation warns about, or something that rules it out.
fn readiness(problem: Option<PullRequestProblem>, status: &PullRequestStatus) -> Readiness {
    match problem {
        Some(PullRequestProblem::NoCli) => {
            return Readiness::Blocked(tr!("Needs the GitHub CLI (gh) on the server"));
        }
        Some(PullRequestProblem::SignedOut) => {
            return Readiness::Blocked(tr!("Run gh auth login on the server first"));
        }
        _ => {}
    }
    if status.state == PullRequestState::Draft {
        return Readiness::Blocked(tr!("A draft: mark it ready for review on GitHub first"));
    }
    if status.mergeable == Some(false) {
        return Readiness::Blocked(tr!("Conflicts with %@", status.base_branch.as_str()));
    }
    let (pending, _, failed) = status.check_counts();
    if failed > 0 {
        Readiness::Careful(tr!("%lld checks failed", count(failed)))
    } else if status.review == ReviewDecision::ChangesRequested {
        Readiness::Careful(tr!("Changes were requested"))
    } else if pending > 0 {
        Readiness::Careful(tr!("%lld checks still run", count(pending)))
    } else {
        Readiness::Ready
    }
}

fn unsupported(error: &ClientError) -> bool {
    match error {
        ClientError::Invalid(code) => *code == ErrorCode::Unsupported,
        ClientError::Server(reply) => reply.code == ErrorCode::Unsupported,
        _ => false,
    }
}

fn state_label(state: PullRequestState) -> SharedString {
    match state {
        PullRequestState::Open => tr!("Open"),
        PullRequestState::Draft => tr!("Draft"),
        PullRequestState::Merged => tr!("Merged"),
        PullRequestState::Closed => tr!("Closed"),
        PullRequestState::Unrecognized(_) => tr!("Unknown"),
    }
}

fn state_color(theme: &Theme, entry: &ThreadPullRequest) -> Hsla {
    entry.status.as_ref().map_or(theme.fg_dim, |status| {
        crate::views::pr_state::tone(theme, status.state)
    })
}

fn state_icon(entry: &ThreadPullRequest) -> Icon {
    entry
        .status
        .as_ref()
        .map_or(Icon::GitPullRequest, |status| {
            crate::views::pr_state::icon(status.state)
        })
}

fn check_glyph(theme: &Theme, state: CheckState) -> (Icon, Hsla) {
    match state {
        CheckState::Passed => (Icon::CircleCheck, theme.diff_add),
        CheckState::Failed => (Icon::CircleX, theme.danger),
        CheckState::Pending => (Icon::Clock, theme.warning),
        _ => (Icon::CircleDashed, theme.fg_dim),
    }
}

fn method_label(method: GitMergeMethod) -> SharedString {
    match method {
        GitMergeMethod::Merge => tr!("Create a merge commit"),
        GitMergeMethod::Squash => tr!("Squash and merge"),
        GitMergeMethod::Rebase => tr!("Rebase and merge"),
    }
}

fn method_name(method: GitMergeMethod) -> SharedString {
    match method {
        GitMergeMethod::Merge => tr!("a merge commit"),
        GitMergeMethod::Squash => tr!("squash"),
        GitMergeMethod::Rebase => tr!("rebase"),
    }
}

/// What a problem of the server's `gh` means for the user.
fn problem_text(problem: PullRequestProblem) -> SharedString {
    match problem {
        PullRequestProblem::NoCli => tr!("The GitHub CLI (gh) is not installed on the server"),
        PullRequestProblem::SignedOut => tr!("The GitHub CLI is signed out: run gh auth login"),
        PullRequestProblem::Offline => tr!("GitHub can't be reached"),
        PullRequestProblem::RateLimited => tr!("GitHub's rate limit is used up; trying later"),
        _ => tr!("GitHub couldn't be read"),
    }
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl ThreadView {
    /// Reads the thread's pull requests now; `refresh` asks the server to
    /// read GitHub again too.
    pub(super) fn ask_pull_requests(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        if self.pulls.unsupported {
            return;
        }
        self.pulls.asking += 1;
        let asking = self.pulls.asking;
        self.pulls.loading = true;
        self.pulls.again = None;
        let task = cx.background_spawn(async move {
            client.thread_pull_requests(session, PullRequestCall::Status { refresh })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| view.took_pull_requests(asking, result, cx));
        })
        .detach();
    }

    fn took_pull_requests(
        &mut self,
        asking: u64,
        result: Result<ThreadPullRequests, ClientError>,
        cx: &mut Context<Self>,
    ) {
        if asking != self.pulls.asking {
            return;
        }
        self.pulls.loading = false;
        let again = match result {
            Ok(reply) => {
                let again = Duration::from_secs(u64::from(reply.again.max(10)));
                self.pulls.reply = Some(reply);
                again
            }
            Err(error) if unsupported(&error) => {
                self.pulls.unsupported = true;
                cx.notify();
                return;
            }
            // Disconnected, or a timeout: the next open asks again.
            Err(_) => AGAIN,
        };
        self.pulls.again = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(again).await;
            let _ = this.update(cx, |view, cx| view.ask_pull_requests(false, cx));
        }));
        cx.notify();
    }

    /// The records said the links changed, or a turn ended.
    pub(super) fn pull_requests_changed(&mut self, links: bool, cx: &mut Context<Self>) {
        if links || self.pulls.reply.is_some() {
            self.ask_pull_requests(links, cx);
        }
    }

    /// The header's chips: open pull requests first, as many as fit.
    pub(super) fn pull_request_chips(&self, fit: Fit, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(reply) = &self.pulls.reply else {
            return Vec::new();
        };
        let most = match fit {
            Fit::Full => 3,
            Fit::Compact => 2,
            Fit::Narrow => 1,
        };
        let mut entries: Vec<&ThreadPullRequest> = reply.pull_requests.iter().collect();
        entries.sort_by_key(|entry| {
            entry.status.as_ref().map_or(1, |status| {
                u8::from(matches!(
                    status.state,
                    PullRequestState::Merged | PullRequestState::Closed
                )) * 2
            })
        });
        let mut chips: Vec<AnyElement> = entries
            .iter()
            .take(most)
            .enumerate()
            .map(|(index, entry)| self.pull_request_chip(index, entry, cx))
            .collect();
        if reply.pull_requests.is_empty()
            && let Some(problem) = reply.problem
            && matches!(
                problem,
                PullRequestProblem::NoCli | PullRequestProblem::SignedOut
            )
        {
            // Without gh nothing links by itself: say why once, quietly.
            chips.push(
                div()
                    .id("thread-pr-problem")
                    .debug_selector(|| "thread-pr-problem".into())
                    .flex_none()
                    .tooltip(self.tooltip_for(problem_text(problem)))
                    .child(IconGlyph::new(
                        Icon::GitPullRequest,
                        self.metrics.icon_sm(),
                        self.theme.fg_dim,
                    ))
                    .into_any_element(),
            );
        }
        chips
    }

    fn pull_request_chip(
        &self,
        index: usize,
        entry: &ThreadPullRequest,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let pr = entry.linked.pr.clone();
        let open = self.draft.menu == Some(DraftMenu::PullRequest)
            && self.pulls.open.as_ref() == Some(&pr);
        let color = state_color(theme, entry);
        let conflicts = entry.status.as_ref().is_some_and(|status| {
            status.state == PullRequestState::Open && status.mergeable == Some(false)
        });
        let mut tip = pr.short();
        let mut checks = None;
        if let Some(status) = &entry.status {
            tip = format!("{tip} · {}", state_label(status.state));
            let (pending, passed, failed) = status.check_counts();
            checks = if failed > 0 {
                Some((Icon::CircleX, theme.danger, failed))
            } else if pending > 0 {
                Some((Icon::Clock, theme.warning, pending))
            } else if passed > 0 {
                Some((Icon::CircleCheck, theme.diff_add, passed))
            } else {
                None
            };
            match status.review {
                ReviewDecision::Approved => tip = format!("{tip} · {}", tr!("Approved")),
                ReviewDecision::ChangesRequested => {
                    tip = format!("{tip} · {}", tr!("Changes requested"));
                }
                _ => {}
            }
            if status.mergeable == Some(false) {
                tip = format!("{tip} · {}", tr!("Conflicts"));
            }
        }
        if entry.linked.watch {
            tip = format!("{tip} · {}", tr!("Watched"));
        }
        let id = SharedString::from(format!("thread-pr-{index}"));
        let chip = div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .flex_none()
            .h(metrics.control_medium())
            .px(metrics.spacing4())
            .flex()
            .items_center()
            .gap(metrics.spacing2())
            .rounded(metrics.radius_sm())
            .text_size(metrics.font_footnote())
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .when(open, |chip| chip.bg(theme.accent_soft))
            .hover(|hover| hover.bg(theme.hover))
            .tooltip(self.tooltip_for(SharedString::from(tip)))
            .on_click(cx.listener(move |view, _, _, cx| view.toggle_pull_request(&pr, cx)))
            .child(IconGlyph::new(state_icon(entry), metrics.icon_sm(), color))
            .child(SharedString::from(format!("#{}", entry.linked.pr.number)))
            .when_some(checks, |chip, (icon, color, number)| {
                chip.child(IconGlyph::new(icon, metrics.icon_xs(), color))
                    .child(
                        div()
                            .text_size(metrics.font_caption())
                            .child(SharedString::from(number.to_string())),
                    )
            })
            .when(conflicts, |chip| {
                chip.child(IconGlyph::new(
                    Icon::TriangleAlert,
                    metrics.icon_xs(),
                    theme.danger,
                ))
            })
            .when(entry.linked.watch, |chip| {
                chip.child(IconGlyph::new(Icon::Eye, metrics.icon_xs(), theme.fg_dim))
            })
            .into_any_element();
        let mut wrapper = div().relative().flex_none().child(chip);
        if open {
            wrapper = wrapper.child(self.draft_popover(
                self.pull_request_panel(entry, cx),
                (gpui::Anchor::TopLeft, px(0.0)),
            ));
        }
        wrapper.into_any_element()
    }

    fn toggle_pull_request(&mut self, pr: &PullRequestRef, cx: &mut Context<Self>) {
        let same = self.pulls.open.as_ref() == Some(pr);
        if !same || self.draft.menu != Some(DraftMenu::PullRequest) {
            self.pulls.open = Some(pr.clone());
            self.pulls.confirm = None;
            self.pulls.choosing = false;
            self.pulls.notice = None;
            if self.draft.menu != Some(DraftMenu::PullRequest) {
                self.toggle_draft_menu(DraftMenu::PullRequest, cx);
            }
            // What the panel shows is read again, unless it was just read.
            self.ask_pull_requests(false, cx);
        } else {
            self.close_draft_menu(cx);
        }
        cx.notify();
    }

    #[allow(clippy::too_many_lines, reason = "The panel, read top to bottom")]
    fn pull_request_panel(&self, entry: &ThreadPullRequest, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let pr = entry.linked.pr.clone();
        let mut panel = div()
            .id("thread-pr-panel")
            .debug_selector(|| "thread-pr-panel".into())
            .occlude()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .w(metrics.scaled(360.0))
            .max_w_full()
            .p(metrics.spacing5())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .shadow_lg()
            .text_size(metrics.font_footnote())
            .text_color(theme.fg_muted)
            .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                view.pulls.confirm = None;
                view.pulls.choosing = false;
                view.close_draft_menu(cx);
            }));
        let line = |text: SharedString, color: Hsla| {
            div()
                .min_w(px(0.0))
                .truncate()
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        if let Some(status) = &entry.status {
            panel = panel
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(metrics.spacing3())
                        .child(IconGlyph::new(
                            state_icon(entry),
                            metrics.icon_md(),
                            state_color(theme, entry),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .text_size(metrics.font_body())
                                .text_color(theme.fg)
                                .child(SharedString::from(format!(
                                    "#{} {}",
                                    pr.number, status.title
                                ))),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(state_color(theme, entry))
                                .child(state_label(status.state)),
                        ),
                )
                .child(line(
                    SharedString::from(format!(
                        "{} · {} → {}",
                        pr.repository, status.head_branch, status.base_branch
                    )),
                    theme.fg_dim,
                ));
            let (pending, passed, failed) = status.check_counts();
            if !status.checks.is_empty() {
                panel = panel.child(line(
                    tr!(
                        "Checks: %lld failed, %lld running, %lld passed",
                        count(failed),
                        count(pending),
                        count(passed)
                    ),
                    theme.fg_muted,
                ));
                let mut checks: Vec<&PullRequestCheck> = status.checks.iter().collect();
                // Failed first, then running.
                checks.sort_by_key(|check| match check.state {
                    CheckState::Failed => 0,
                    CheckState::Pending => 1,
                    _ => 2,
                });
                let row = metrics.scaled(CHECK_ROW);
                panel = panel.child(
                    div()
                        .id("thread-pr-checks")
                        .debug_selector(|| "thread-pr-checks".into())
                        .flex()
                        .flex_col()
                        .max_h(row * CHECK_ROWS_SHOWN)
                        .overflow_y_scroll()
                        .children(
                            checks
                                .iter()
                                .take(LISTED_CHECKS)
                                .enumerate()
                                .map(|(index, check)| self.check_row(index, check, cx)),
                        ),
                );
                if checks.len() > CHECK_ROWS {
                    panel = panel.child(line(
                        tr!(
                            "%lld of %lld checks shown; scroll for more",
                            count(CHECK_ROWS),
                            count(checks.len())
                        ),
                        theme.fg_dim,
                    ));
                }
                if checks.len() > LISTED_CHECKS {
                    panel = panel.child(line(
                        tr!(
                            "The first %lld are listed; %lld more are on GitHub",
                            count(LISTED_CHECKS),
                            count(checks.len() - LISTED_CHECKS)
                        ),
                        theme.fg_dim,
                    ));
                }
            }
            let review = match status.review {
                ReviewDecision::Approved => Some((tr!("Approved"), theme.diff_add)),
                ReviewDecision::ChangesRequested => Some((tr!("Changes requested"), theme.danger)),
                ReviewDecision::ReviewRequired => Some((tr!("Review required"), theme.warning)),
                _ => None,
            };
            if let Some((text, color)) = review {
                panel = panel.child(line(text, color));
            }
            if status.unresolved > 0 {
                panel = panel.child(line(
                    tr!(
                        "%lld unresolved review threads",
                        i64::from(status.unresolved)
                    ),
                    theme.warning,
                ));
            }
            if status.mergeable == Some(false) {
                panel = panel.child(line(
                    tr!("Conflicts with %@", status.base_branch.as_str()),
                    theme.danger,
                ));
            }
        } else {
            panel = panel.child(line(SharedString::from(pr.short()), theme.fg));
            let waiting = if self.pulls.loading {
                tr!("Reading it from GitHub…")
            } else {
                tr!("Not read yet")
            };
            panel = panel.child(line(waiting, theme.fg_dim));
        }
        if let Some(reply) = &self.pulls.reply
            && let Some(problem) = reply.problem
        {
            panel = panel.child(line(problem_text(problem), theme.warning));
        }
        panel = panel.child(self.pull_request_actions(entry, cx));
        if let Some(merge) = self.merge_section(entry, cx) {
            panel = panel.child(merge);
        }
        if let Some((text, failed)) = &self.pulls.notice {
            panel = panel.child(
                div()
                    .text_color(if *failed {
                        theme.danger
                    } else {
                        theme.fg_muted
                    })
                    .child(SharedString::from(text.clone())),
            );
        }
        panel.into_any_element()
    }

    fn check_row(
        &self,
        index: usize,
        check: &PullRequestCheck,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let (icon, color) = check_glyph(theme, check.state);
        let url = check.url.clone();
        div()
            .id(SharedString::from(format!("thread-pr-check-{index}")))
            .flex()
            .flex_none()
            .h(metrics.scaled(CHECK_ROW))
            .items_center()
            .gap(metrics.spacing3())
            .px(metrics.spacing2())
            .rounded(metrics.radius_sm())
            .when(url.is_some(), |row| {
                row.cursor_pointer().hover(|hover| hover.bg(theme.hover))
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                if let Some(url) = &url {
                    view.close_draft_menu(cx);
                    cx.emit(ThreadViewEvent::OpenLink(url.clone()));
                }
            }))
            .child(IconGlyph::new(icon, metrics.icon_xs(), color))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_color(theme.fg)
                    .child(SharedString::from(check.name.clone())),
            )
            .into_any_element()
    }

    /// A small button of the panel.
    fn panel_button(
        &self,
        id: &'static str,
        label: SharedString,
        enabled: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.panel_button_as(id, label, enabled, false, on_click, cx)
    }

    /// A button of the panel; the `primary` one is the action to take.
    fn panel_button_as(
        &self,
        id: &'static str,
        label: SharedString,
        enabled: bool,
        primary: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id(id)
            .debug_selector(|| id.into())
            .flex_none()
            .px(metrics.spacing4())
            .py(metrics.spacing2())
            .rounded(metrics.radius_sm())
            .border_1()
            .when(primary, |button| {
                button
                    .border_color(theme.accent)
                    .bg(theme.accent)
                    .text_color(theme.accent_foreground)
                    .font_weight(gpui::FontWeight::MEDIUM)
            })
            .when(!primary, |button| {
                button.border_color(theme.border).text_color(theme.fg)
            })
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .when(!primary, |button| {
                        button.hover(|hover| hover.bg(theme.hover))
                    })
                    .on_click(cx.listener(move |view, _, _, cx| on_click(view, cx)))
            })
            .when(!enabled, |button| button.opacity(0.5))
            .child(label)
            .into_any_element()
    }

    fn pull_request_actions(
        &self,
        entry: &ThreadPullRequest,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let url = entry.linked.pr.url();
        let pr = entry.linked.pr.clone();
        let watch = entry.linked.watch;
        let busy = self.pulls.busy;
        div()
            .flex()
            .flex_wrap()
            .gap(self.metrics.spacing3())
            .child(self.panel_button(
                "thread-pr-open",
                tr!("Open on GitHub"),
                true,
                move |view, cx| {
                    view.close_draft_menu(cx);
                    cx.emit(ThreadViewEvent::OpenLink(url.clone()));
                },
                cx,
            ))
            .child(self.panel_button(
                "thread-pr-watch",
                if watch {
                    tr!("Stop watching")
                } else {
                    tr!("Watch")
                },
                !busy,
                move |view, cx| {
                    view.pull_request_call(
                        PullRequestCall::Watch {
                            pr: pr.clone(),
                            on: !watch,
                        },
                        cx,
                    );
                },
                cx,
            ))
            .child(self.panel_button(
                "thread-pr-refresh",
                tr!("Refresh"),
                !self.pulls.loading,
                |view, cx| view.ask_pull_requests(true, cx),
                cx,
            ))
            .into_any_element()
    }

    /// The merge buttons, one per method the repository allows, and the
    /// confirmation that names the pull request and the method.
    #[allow(clippy::too_many_lines, reason = "The buttons, then the confirmation")]
    fn merge_section(
        &self,
        entry: &ThreadPullRequest,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let status = entry.status.as_ref()?;
        if !matches!(
            status.state,
            PullRequestState::Open | PullRequestState::Draft
        ) || status.merge_methods.is_empty()
        {
            return None;
        }
        let (theme, metrics) = (&self.theme, &self.metrics);
        let busy = self.pulls.busy;
        let readiness = readiness(
            self.pulls.reply.as_ref().and_then(|reply| reply.problem),
            status,
        );
        if let (Some(confirm), false) = (
            &self.pulls.confirm,
            matches!(readiness, Readiness::Blocked(_)),
        ) {
            let pr = &entry.linked.pr;
            let own = pr.repository.split_once('/').map_or("", |(_, path)| path);
            // From a fork the head names its owner.
            let head_branch = match status.head_repository.split_once('/') {
                Some((owner, _)) if !status.head_repository.eq_ignore_ascii_case(own) => {
                    format!("{owner}:{}", status.head_branch)
                }
                _ => status.head_branch.clone(),
            };
            let (pending, _, failed) = status.check_counts();
            let mut warnings = Vec::new();
            if failed > 0 {
                warnings.push(tr!("%lld checks failed", count(failed)));
            }
            if pending > 0 {
                warnings.push(tr!("%lld checks still run", count(pending)));
            }
            if status.review == ReviewDecision::ChangesRequested {
                warnings.push(tr!("Changes were requested"));
            }
            if status.mergeable == Some(false) {
                warnings.push(tr!("It conflicts with its base"));
            }
            let lines = [
                tr!("Merge %@ “%@”?", pr.short().as_str(), status.title.as_str()),
                tr!("%@ into %@", head_branch.as_str(), confirm.base.as_str()),
                tr!(
                    "By %@, at commit %@",
                    method_name(confirm.method).as_ref(),
                    &confirm.head[..confirm.head.len().min(10)]
                ),
            ];
            return Some(
                div()
                    .id("thread-pr-merge-confirmation")
                    .debug_selector(|| "thread-pr-merge-confirmation".into())
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .p(metrics.spacing3())
                    .rounded(metrics.radius_md())
                    .bg(theme.surface)
                    .children(lines.into_iter().enumerate().map(|(index, line)| {
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(if index == 0 { theme.fg } else { theme.fg_muted })
                            .child(line)
                    }))
                    .children(warnings.into_iter().map(|warning| {
                        div()
                            .flex()
                            .items_center()
                            .gap(metrics.spacing2())
                            .text_color(theme.danger)
                            .child(IconGlyph::new(
                                Icon::TriangleAlert,
                                metrics.icon_xs(),
                                theme.danger,
                            ))
                            .child(warning)
                    }))
                    .child(
                        div()
                            .flex()
                            .gap(metrics.spacing3())
                            .child(self.panel_button(
                                "thread-pr-merge-confirm",
                                if busy {
                                    tr!("Merging…")
                                } else {
                                    tr!("Merge")
                                },
                                !busy,
                                Self::merge_confirmed,
                                cx,
                            ))
                            .child(self.panel_button(
                                "thread-pr-merge-cancel",
                                tr!("Cancel"),
                                !busy,
                                |view, cx| {
                                    view.pulls.confirm = None;
                                    view.pulls.choosing = false;
                                    cx.notify();
                                },
                                cx,
                            )),
                    )
                    .into_any_element(),
            );
        }
        let (head, base) = (status.head_oid.clone(), status.base_branch.clone());
        if self.pulls.choosing && !matches!(readiness, Readiness::Blocked(_)) {
            return Some(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(metrics.spacing3())
                    .children(status.merge_methods.iter().map(|method| {
                        let (method, head, base) = (*method, head.clone(), base.clone());
                        let id = match method {
                            GitMergeMethod::Merge => "thread-pr-merge-commit",
                            GitMergeMethod::Squash => "thread-pr-merge-squash",
                            GitMergeMethod::Rebase => "thread-pr-merge-rebase",
                        };
                        self.panel_button(
                            id,
                            method_label(method),
                            !busy,
                            move |view, cx| {
                                view.pulls.confirm = Some(Confirm {
                                    method,
                                    head: head.clone(),
                                    base: base.clone(),
                                    operation: OperationId::new(),
                                });
                                view.pulls.notice = None;
                                cx.notify();
                            },
                            cx,
                        )
                    }))
                    .child(self.panel_button(
                        "thread-pr-merge-choice-cancel",
                        tr!("Cancel"),
                        true,
                        |view, cx| {
                            view.pulls.choosing = false;
                            cx.notify();
                        },
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        // One button; what stands in its way is said beside it.
        let (enabled, primary, why) = match &readiness {
            Readiness::Ready => (!busy, true, None),
            Readiness::Careful(why) => (!busy, false, Some((why.clone(), theme.warning))),
            Readiness::Blocked(why) => (false, false, Some((why.clone(), theme.fg_muted))),
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap(metrics.spacing3())
                .child(self.panel_button_as(
                    "thread-pr-merge",
                    tr!("Merge…"),
                    enabled,
                    primary,
                    |view, cx| {
                        view.pulls.choosing = true;
                        view.pulls.notice = None;
                        cx.notify();
                    },
                    cx,
                ))
                .children(why.map(|(why, color)| {
                    div()
                        .id("thread-pr-merge-why")
                        .debug_selector(|| "thread-pr-merge-why".into())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(color)
                        .child(why)
                }))
                .into_any_element(),
        )
    }

    /// Merges what the confirmation named: that pull request, at that head,
    /// as one operation however often it is asked.
    fn merge_confirmed(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let (Some(pr), Some(confirm)) = (self.pulls.open.clone(), self.pulls.confirm.clone())
        else {
            return;
        };
        if self.pulls.busy {
            return;
        }
        self.pulls.busy = true;
        let merge = PullRequestMerge {
            pr,
            method: confirm.method,
            expected_head: confirm.head,
            operation: confirm.operation,
            delete_branch: false,
            expected_base: Some(confirm.base),
            // The user saw the checks in the confirmation.
            despite_checks: true,
        };
        let task =
            cx.background_spawn(async move { client.merge_thread_pull_request(session, merge) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.pulls.busy = false;
                match result {
                    Ok(text) => {
                        view.pulls.confirm = None;
                        view.pulls.notice = Some((text, false));
                    }
                    // The confirmation stays: asking again is the same merge.
                    Err(error) => view.pulls.notice = Some((error.to_string(), true)),
                }
                view.ask_pull_requests(true, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Links, unlinks or watches; the answer is how they stand then.
    fn pull_request_call(&mut self, call: PullRequestCall, cx: &mut Context<Self>) {
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        self.pulls.busy = true;
        self.pulls.asking += 1;
        let asking = self.pulls.asking;
        let task = cx.background_spawn(async move { client.thread_pull_requests(session, call) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.pulls.busy = false;
                match result {
                    Ok(reply) => view.took_pull_requests(asking, Ok(reply), cx),
                    Err(error) => {
                        view.pulls.notice = Some((error.to_string(), true));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muxy_protocol::PullRequestStatus;

    fn status(state: PullRequestState, checks: &[CheckState]) -> PullRequestStatus {
        PullRequestStatus {
            title: "t".into(),
            state,
            head_branch: "feature".into(),
            head_oid: "0".repeat(40),
            base_branch: "main".into(),
            head_repository: "acme/shop".into(),
            checks: checks
                .iter()
                .map(|state| PullRequestCheck {
                    name: "c".into(),
                    state: *state,
                    url: None,
                })
                .collect(),
            review: ReviewDecision::None,
            unresolved: 0,
            mergeable: Some(true),
            merge_methods: vec![GitMergeMethod::Squash],
            fetched: 0,
        }
    }

    #[test]
    fn merging_is_the_main_action_only_when_nothing_stands_in_the_way() {
        let open = |checks: &[CheckState]| status(PullRequestState::Open, checks);
        assert_eq!(
            readiness(None, &open(&[CheckState::Passed])),
            Readiness::Ready
        );
        assert_eq!(readiness(None, &open(&[])), Readiness::Ready);
        // Failed or running checks, and requested changes, only warn.
        assert!(matches!(
            readiness(None, &open(&[CheckState::Passed, CheckState::Failed])),
            Readiness::Careful(_)
        ));
        assert!(matches!(
            readiness(None, &open(&[CheckState::Pending])),
            Readiness::Careful(_)
        ));
        let mut changes = open(&[CheckState::Passed]);
        changes.review = ReviewDecision::ChangesRequested;
        assert!(matches!(readiness(None, &changes), Readiness::Careful(_)));
        // Conflicts, drafts and a missing or signed-out gh rule it out.
        let mut conflict = open(&[CheckState::Passed]);
        conflict.mergeable = Some(false);
        assert!(matches!(readiness(None, &conflict), Readiness::Blocked(_)));
        let draft = status(PullRequestState::Draft, &[]);
        assert!(matches!(readiness(None, &draft), Readiness::Blocked(_)));
        for problem in [PullRequestProblem::NoCli, PullRequestProblem::SignedOut] {
            assert!(matches!(
                readiness(Some(problem), &open(&[CheckState::Passed])),
                Readiness::Blocked(_)
            ));
        }
        // A problem that only delays news doesn't.
        assert_eq!(
            readiness(
                Some(PullRequestProblem::Offline),
                &open(&[CheckState::Passed])
            ),
            Readiness::Ready
        );
    }
}
