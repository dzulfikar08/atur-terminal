//! What a new thread's screen does to the project's repository before the
//! first prompt: switch or create a branch, commit, push, and start in a
//! worktree of its own. It asks the server over the thread's own connection
//! and shows what Git answered, errors included, on the screen.

use std::os::unix::ffi::OsStrExt;

use gpui::{AppContext, Context, Entity, Focusable, SharedString, Subscription, Window};
use muxy_client::{Client, ClientError};
use muxy_protocol::{
    GitAction, GitReply, GitRequest, OperationId, ProjectId, ReplyBody, ServerPath, StartThread,
    WorktreeAction, WorktreeIntent, WorktreeOptions,
};
use muxy_ui::text_input::{InputEvent, InputStyle, TextInput};
use muxy_ui::tr;

use super::{ThreadView, ThreadViewEvent};

/// Where a new thread runs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Checkout {
    /// The project's folder as it is.
    #[default]
    Current,
    /// A worktree on a new branch, made when the first prompt is sent.
    Worktree,
}

/// The menu that is open on the new-thread screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DraftMenu {
    Checkout,
    Branch,
    /// The branch menu of the project card.
    CardBranch,
    Opener,
    Commit,
    /// A started thread's Git menu: commit, push, create a pull request.
    Git,
    /// A started thread's overflow menu.
    More,
}

/// What a commit button does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CommitMode {
    Commit,
    CommitAndPush,
}

/// The message field of an open commit form.
pub(super) struct CommitForm {
    pub(super) mode: CommitMode,
    pub(super) input: Entity<TextInput>,
    _subscription: Subscription,
}

/// The field of a new branch's name, while the branch menu asks for one.
pub(super) struct NewBranch {
    pub(super) input: Entity<TextInput>,
    _subscription: Subscription,
}

/// A worktree this screen made for the thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Created {
    project: ProjectId,
    directory: ServerPath,
}

/// One change of the repository the screen asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Step {
    Commit(String),
    Push,
    Switch(String),
    Create(String),
}

impl Step {
    fn action(&self) -> GitAction {
        match self {
            Self::Commit(message) => GitAction::Commit {
                message: message.clone(),
                stage_all: true,
            },
            // The server pushes to the branch's upstream, and sets it on the
            // first push. It never forces.
            Self::Push => GitAction::Push {
                set_upstream: false,
            },
            Self::Switch(branch) => GitAction::SwitchBranch(branch.clone()),
            Self::Create(branch) => GitAction::CreateBranch(branch.clone()),
        }
    }
}

/// A step that ran, with the commit it made.
type Done = (Step, Option<String>);

/// The choices and the progress of the new-thread screen.
pub(super) struct Draft {
    pub(super) menu: Option<DraftMenu>,
    pub(super) checkout: Checkout,
    /// The branch a new worktree starts from; the current branch when `None`.
    pub(super) base: Option<String>,
    /// A branch to switch to once the reader confirms that uncommitted
    /// changes come along.
    pub(super) confirm: Option<String>,
    pub(super) creating: Option<NewBranch>,
    pub(super) commit: Option<CommitForm>,
    /// Git is changing the repository.
    pub(super) working: bool,
    /// What the last change did.
    pub(super) notice: Option<String>,
    /// What Git said when the last change failed.
    pub(super) failure: Option<String>,
    /// The worktree made for the first prompt, kept so a retry after a
    /// failed start does not make another.
    created: Option<Created>,
    worktree_operation: OperationId,
    /// Worktrees that could not be made, which names the next try differently.
    attempts: u32,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            menu: None,
            checkout: Checkout::Current,
            base: None,
            confirm: None,
            creating: None,
            commit: None,
            working: false,
            notice: None,
            failure: None,
            created: None,
            worktree_operation: OperationId::new(),
            attempts: 0,
        }
    }
}

impl Draft {
    /// Whether one of the screen's own text fields has focus.
    pub(super) fn field_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.creating
            .iter()
            .map(|new| &new.input)
            .chain(self.commit.iter().map(|form| &form.input))
            .any(|input| input.focus_handle(cx).contains_focused(window, cx))
    }

    /// The worktree made for the first prompt, when that prompt is to start
    /// in a new worktree: the current checkout never uses it.
    fn reusable(&self) -> Option<&Created> {
        self.created
            .as_ref()
            .filter(|_| self.checkout == Checkout::Worktree)
    }

    /// Lets go of the worktree made earlier when the catalog no longer lists
    /// it, so choosing a new worktree again makes a fresh one.
    fn forget_unlisted(&mut self, listed: &[ProjectId]) {
        if self
            .created
            .as_ref()
            .is_some_and(|created| !listed.contains(&created.project))
        {
            self.created = None;
        }
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.confirm = None;
        self.creating = None;
    }
}

/// A branch name for the worktree of a thread that starts with `prompt`: its
/// first line as a slug, or `atur-thread` for a prompt without words, made
/// unique among the `taken` names. `attempt` moves the name on after a try
/// that Git refused.
pub(super) fn worktree_branch(prompt: &str, taken: impl Fn(&str) -> bool, attempt: u32) -> String {
    let line = prompt.lines().find(|line| !line.trim().is_empty());
    let mut slug = String::new();
    for c in line.unwrap_or_default().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_end_matches('-');
    let base = if slug.is_empty() {
        "atur-thread".to_owned()
    } else {
        format!("atur-{slug}")
    };
    let mut number = attempt.max(1);
    loop {
        let name = if number == 1 {
            base.clone()
        } else {
            format!("{base}-{number}")
        };
        if !taken(&name) {
            return name;
        }
        number += 1;
    }
}

/// The shortest unambiguous-enough form of a commit hash.
fn short(hash: &str) -> &str {
    hash.get(..7).unwrap_or(hash)
}

/// What the steps that ran say, or what failed: `Ok` is a notice, `Err` the
/// message of the first failure, naming what had already worked.
fn summarize(done: &[Done], failed: Option<(&Step, &str)>) -> Result<String, String> {
    let committed = done.iter().find_map(|(step, hash)| match step {
        Step::Commit(_) => hash.as_deref().map(short),
        _ => None,
    });
    let pushed = done.iter().any(|(step, _)| *step == Step::Push);
    if let Some((step, error)) = failed {
        return Err(match (step, committed) {
            (Step::Commit(_), _) => tr!("Couldn't commit: %@", error).to_string(),
            (Step::Push, Some(hash)) => {
                tr!("Committed %@, but couldn't push: %@", hash, error).to_string()
            }
            (Step::Push, None) => tr!("Couldn't push: %@", error).to_string(),
            (Step::Switch(branch), _) => {
                tr!("Couldn't switch to %@: %@", branch, error).to_string()
            }
            (Step::Create(branch), _) => tr!("Couldn't create %@: %@", branch, error).to_string(),
        });
    }
    Ok(match (done.last(), committed, pushed) {
        (_, Some(hash), true) => tr!("Committed %@ and pushed", hash).to_string(),
        (_, Some(hash), false) => tr!("Committed %@", hash).to_string(),
        (Some((Step::Switch(branch), _)), ..) => tr!("Switched to %@", branch).to_string(),
        (Some((Step::Create(branch), _)), ..) => tr!("Created %@", branch).to_string(),
        _ => tr!("Pushed").to_string(),
    })
}

impl ThreadView {
    /// The project commits, pushes and branch changes go to: the one whose
    /// repository the card and the header show. A thread that started in a
    /// worktree acts on that worktree's project, not on its parent.
    pub(crate) fn git_target(&self) -> ProjectId {
        self.place
            .as_ref()
            .and_then(|place| place.git_project)
            .unwrap_or(self.project)
    }

    /// Opens or closes `menu`.
    pub(super) fn toggle_draft_menu(&mut self, menu: DraftMenu, cx: &mut Context<Self>) {
        self.menu = None;
        let open = self.draft.menu != Some(menu);
        self.draft.close_menu();
        self.draft.menu = open.then_some(menu);
        cx.notify();
    }

    pub(super) fn close_draft_menu(&mut self, cx: &mut Context<Self>) {
        self.draft.close_menu();
        cx.notify();
    }

    pub(super) fn choose_checkout(&mut self, checkout: Checkout, cx: &mut Context<Self>) {
        if checkout == Checkout::Worktree {
            let listed = self
                .place
                .as_ref()
                .and_then(|place| place.draft.as_ref())
                .map(|draft| draft.worktrees.clone());
            if let Some(listed) = listed {
                self.draft.forget_unlisted(&listed);
            }
        }
        self.draft.checkout = checkout;
        self.draft.close_menu();
        cx.notify();
    }

    /// Picks `branch` in the branch menu: the base of a new worktree, or the
    /// branch to switch to, after the reader confirms uncommitted changes
    /// coming along.
    pub(super) fn choose_branch(&mut self, branch: &str, cx: &mut Context<Self>) {
        if self.branch_switch_blocker().is_some() {
            self.draft.close_menu();
            cx.notify();
            return;
        }
        if self.draft.checkout == Checkout::Worktree {
            self.draft.base = Some(branch.to_owned());
            self.draft.close_menu();
            cx.notify();
            return;
        }
        let uncommitted = self
            .place
            .as_ref()
            .and_then(|place| place.draft.as_ref()?.repo.as_ref())
            .is_some_and(|repo| repo.uncommitted > 0);
        if uncommitted {
            self.draft.confirm = Some(branch.to_owned());
            cx.notify();
        } else {
            self.draft.close_menu();
            self.run_git(vec![Step::Switch(branch.to_owned())], cx);
        }
    }

    pub(super) fn confirm_switch(&mut self, cx: &mut Context<Self>) {
        if let Some(branch) = self.draft.confirm.take() {
            self.draft.close_menu();
            self.run_git(vec![Step::Switch(branch)], cx);
        }
    }

    /// Asks for the name of a new branch in the branch menu.
    pub(super) fn begin_new_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.branch_switch_blocker().is_some() {
            return;
        }
        let input = self.draft_input(muxy_ui::l10n::tr_key!("New branch name"), cx);
        let subscription = cx.subscribe(&input, |view: &mut Self, _, event, cx| match event {
            InputEvent::Submitted => view.create_branch(cx),
            InputEvent::Cancelled => view.close_draft_menu(cx),
            InputEvent::Changed => {}
        });
        input.focus_handle(cx).focus(window);
        self.draft.creating = Some(NewBranch {
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn create_branch(&mut self, cx: &mut Context<Self>) {
        let Some(new) = &self.draft.creating else {
            return;
        };
        let name = new.input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.draft.close_menu();
        self.run_git(vec![Step::Create(name)], cx);
    }

    /// A one-line field in the draft's own style.
    pub(super) fn draft_input(
        &self,
        placeholder: &'static str,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let style = InputStyle::compact(&self.theme, &self.metrics);
        cx.new(|cx| TextInput::new(style, cx).with_placeholder_key(placeholder))
    }

    /// Shows the commit form for `mode`, or hides it when that is what shows.
    pub(super) fn toggle_commit_form(
        &mut self,
        mode: CommitMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft.close_menu();
        if self
            .draft
            .commit
            .as_ref()
            .is_some_and(|form| form.mode == mode)
        {
            self.draft.commit = None;
            cx.notify();
            return;
        }
        let input = match self.draft.commit.take() {
            Some(form) => form.input,
            None => self.draft_input(muxy_ui::l10n::tr_key!("Commit message"), cx),
        };
        let subscription = cx.subscribe(&input, |view: &mut Self, _, event, cx| match event {
            InputEvent::Submitted => view.submit_commit(cx),
            InputEvent::Cancelled => {
                view.draft.commit = None;
                cx.notify();
            }
            InputEvent::Changed => {}
        });
        input.focus_handle(cx).focus(window);
        self.draft.commit = Some(CommitForm {
            mode,
            input,
            _subscription: subscription,
        });
        self.draft.failure = None;
        self.draft.notice = None;
        cx.notify();
    }

    /// Commits everything with the typed message, and pushes when the form
    /// says so.
    pub(super) fn submit_commit(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.draft.commit else {
            return;
        };
        let (mode, message) = (form.mode, form.input.read(cx).text().trim().to_owned());
        if message.is_empty() {
            self.draft.failure = Some(tr!("Enter a commit message.").to_string());
            cx.notify();
            return;
        }
        let mut steps = vec![Step::Commit(message)];
        if mode == CommitMode::CommitAndPush {
            steps.push(Step::Push);
        }
        self.run_git(steps, cx);
    }

    pub(super) fn push_branch(&mut self, cx: &mut Context<Self>) {
        self.draft.close_menu();
        self.run_git(vec![Step::Push], cx);
    }

    /// Runs `steps` one after the other on the server, stopping at the first
    /// that fails, and shows the outcome. Nothing runs while another change
    /// is under way.
    fn run_git(&mut self, steps: Vec<Step>, cx: &mut Context<Self>) {
        if self.draft.working {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.draft.failure = Some(tr!("Not connected to the server yet.").to_string());
            cx.notify();
            return;
        };
        let project = self.git_target();
        self.draft.working = true;
        self.draft.failure = None;
        self.draft.notice = None;
        let task = cx.background_spawn(async move {
            let mut done: Vec<Done> = Vec::new();
            for step in steps {
                let request = GitRequest {
                    project,
                    action: step.action(),
                };
                match client.git(request) {
                    Ok(reply) => {
                        let hash = match reply {
                            GitReply::Commit(hash) => Some(hash),
                            _ => None,
                        };
                        done.push((step, hash));
                    }
                    Err(error) => return (done, Some((step, error))),
                }
            }
            (done, None)
        });
        cx.spawn(async move |this, cx| {
            let (done, failed) = task.await;
            let _ = this.update(cx, |view, cx| view.git_finished(&done, failed.as_ref(), cx));
        })
        .detach();
        cx.notify();
    }

    fn git_finished(
        &mut self,
        done: &[Done],
        failed: Option<&(Step, ClientError)>,
        cx: &mut Context<Self>,
    ) {
        self.draft.working = false;
        let error = failed
            .as_ref()
            .map(|(step, error)| (step, error.to_string()));
        match summarize(
            done,
            error.as_ref().map(|(step, error)| (*step, error.as_str())),
        ) {
            Ok(notice) => {
                self.draft.notice = Some(notice);
                self.draft.commit = None;
            }
            Err(failure) => self.draft.failure = Some(failure),
        }
        // Part of it may have happened, so the app reads the repository
        // again either way.
        cx.emit(ThreadViewEvent::GitChanged);
        cx.notify();
    }

    /// What the card shows of the last change: its notice, or its error.
    pub(super) fn draft_message(&self) -> Option<(SharedString, bool)> {
        self.draft
            .failure
            .clone()
            .map(|failure| (SharedString::from(failure), true))
            .or_else(|| {
                self.draft
                    .notice
                    .clone()
                    .map(|notice| (SharedString::from(notice), false))
            })
    }

    /// Starts the draft's thread with `start`, in a new worktree first when
    /// that is the chosen checkout. Answers through [`Self::sent`].
    pub(super) fn start_draft(
        &mut self,
        mut start: StartThread,
        client: Client,
        cx: &mut Context<Self>,
    ) {
        let created = self.draft.reusable().cloned();
        let job = if self.draft.checkout == Checkout::Worktree && created.is_none() {
            match self.worktree_job(start.prompt.as_deref().unwrap_or_default()) {
                Ok(job) => Some(job),
                Err(error) => {
                    self.busy = None;
                    self.error = Some(error);
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let task = cx.background_spawn(async move {
            let mut created = created;
            if let Some((root, intent)) = job {
                let request = GitRequest {
                    project: root,
                    action: GitAction::Worktree(intent),
                };
                match client.git(request) {
                    Ok(
                        GitReply::Project(project) | GitReply::WorktreeSetupFailed { project, .. },
                    ) => {
                        created = Some(Created {
                            project: project.id,
                            directory: project.directory,
                        });
                    }
                    Ok(other) => {
                        let error = ClientError::UnexpectedReply(Box::new(ReplyBody::Git(other)));
                        return (None, Err(error));
                    }
                    Err(error) => return (None, Err(error)),
                }
            }
            if let Some(created) = &created {
                start.project = created.project;
                start.directory = created.directory.clone();
            }
            let started = client.start_thread(start);
            (created, started)
        });
        cx.spawn(async move |this, cx| {
            let (created, started) = task.await;
            let _ = this.update(cx, |view, cx| {
                view.draft_started(created.as_ref(), started, cx);
            });
        })
        .detach();
    }

    fn draft_started(
        &mut self,
        created: Option<&Created>,
        started: Result<muxy_protocol::SessionInfo, ClientError>,
        cx: &mut Context<Self>,
    ) {
        if let Some(created) = created {
            self.draft.created = Some(created.clone());
            if started.is_ok() {
                let directory =
                    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&created.directory.0));
                self.directory = created.directory.clone();
                self.root.clone_from(&directory);
                cx.emit(ThreadViewEvent::Relocated(directory));
            }
        } else if matches!(
            started,
            Err(ClientError::Server(_) | ClientError::Invalid(_))
        ) && self.draft.checkout == Checkout::Worktree
        {
            // The worktree was refused: the next try names it differently
            // and asks as a new operation.
            self.draft.attempts += 1;
            self.draft.worktree_operation = OperationId::new();
        }
        self.sent(started.map(|info| Some(info.id)), cx);
        if created.is_some() {
            cx.emit(ThreadViewEvent::GitChanged);
        }
    }

    /// The request that makes the worktree of a thread starting with
    /// `prompt`, and the project it is made under.
    fn worktree_job(&self, prompt: &str) -> Result<(ProjectId, WorktreeIntent), String> {
        let draft = self
            .place
            .as_ref()
            .and_then(|place| place.draft.as_ref())
            .ok_or_else(|| tr!("This folder is not ready yet.").to_string())?;
        let plan = draft
            .worktree
            .as_ref()
            .ok_or_else(|| tr!("A worktree can't be made for this project.").to_string())?;
        let repo = draft
            .repo
            .as_ref()
            .ok_or_else(|| tr!("A worktree needs a Git repository.").to_string())?;
        let branch = worktree_branch(
            prompt,
            |name| repo.branches.iter().any(|branch| branch.name == name),
            self.draft.attempts + 1,
        );
        let directory = plan.directory(&branch)?;
        let base = self
            .draft
            .base
            .clone()
            .or_else(|| {
                repo.branches
                    .iter()
                    .find(|branch| branch.current)
                    .map(|branch| branch.name.clone())
            })
            .unwrap_or_else(|| "HEAD".to_owned());
        let intent = WorktreeIntent {
            operation: self.draft.worktree_operation,
            // Setup hooks need the reader's approval, so none run here.
            options: Some(WorktreeOptions {
                name: Some(branch.clone()),
                hooks: None,
            }),
            action: WorktreeAction::Create {
                project: ProjectId::new(),
                directory: ServerPath(directory.as_os_str().as_bytes().to_vec()),
                branch,
                base: Some(base),
            },
        };
        Ok((draft.root, intent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_branch_is_the_first_line_as_a_short_slug() {
        let free = |_: &str| false;
        assert_eq!(
            worktree_branch("Fix the login bug!\nmore detail", free, 1),
            "atur-fix-the-login-bug"
        );
        assert_eq!(
            worktree_branch("\n  Ünïcode & symbols?? \n", free, 1),
            "atur-n-code-symbols"
        );
        // Long titles are cut without leaving a dangling dash.
        let long = worktree_branch(&format!("{} tail", "word ".repeat(20)), free, 1);
        assert!(long.len() <= "atur-".len() + 40, "{long}");
        assert!(!long.ends_with('-'), "{long}");
        // No words at all still gives a valid name.
        assert_eq!(worktree_branch("", free, 1), "atur-thread");
        assert_eq!(worktree_branch("  ???  ", free, 1), "atur-thread");
    }

    #[test]
    fn a_worktree_branch_never_takes_a_name_that_exists() {
        let taken = |name: &str| matches!(name, "atur-fix" | "atur-fix-2");
        assert_eq!(worktree_branch("fix", taken, 1), "atur-fix-3");
        // A refused try moves on from its own number.
        assert_eq!(worktree_branch("fix", |_| false, 2), "atur-fix-2");
        assert_eq!(worktree_branch("fix", taken, 2), "atur-fix-3");
    }

    #[test]
    fn a_failed_push_after_a_commit_says_the_commit_went_through() {
        let commit = (Step::Commit("msg".into()), Some("abcdef1234567".into()));
        let ok = summarize(&[commit.clone(), (Step::Push, None)], None);
        assert_eq!(
            ok,
            Ok(tr!("Committed %@ and pushed", "abcdef1").to_string())
        );
        let commit_only = summarize(std::slice::from_ref(&commit), None);
        assert_eq!(commit_only, Ok(tr!("Committed %@", "abcdef1").to_string()));

        let failed = summarize(&[commit], Some((&Step::Push, "remote rejected")));
        assert_eq!(
            failed,
            Err(tr!(
                "Committed %@, but couldn't push: %@",
                "abcdef1",
                "remote rejected"
            )
            .to_string())
        );
        assert_eq!(
            summarize(&[], Some((&Step::Push, "no remote"))),
            Err(tr!("Couldn't push: %@", "no remote").to_string())
        );
        assert_eq!(
            summarize(&[], Some((&Step::Commit("m".into()), "nothing to commit"))),
            Err(tr!("Couldn't commit: %@", "nothing to commit").to_string())
        );
        assert_eq!(
            summarize(&[], Some((&Step::Switch("dev".into()), "would overwrite"))),
            Err(tr!("Couldn't switch to %@: %@", "dev", "would overwrite").to_string())
        );
    }

    #[test]
    fn a_made_worktree_is_only_used_for_a_new_worktree_and_only_while_listed() {
        let made = Created {
            project: ProjectId::new(),
            directory: ServerPath(b"/work/atur.fix".to_vec()),
        };
        let mut draft = Draft {
            created: Some(made.clone()),
            ..Draft::default()
        };
        assert_eq!(draft.reusable(), None, "the current checkout ignores it");
        draft.checkout = Checkout::Worktree;
        assert_eq!(draft.reusable(), Some(&made));
        // Back to the current checkout and again: still there while listed.
        draft.checkout = Checkout::Current;
        draft.forget_unlisted(&[made.project]);
        draft.checkout = Checkout::Worktree;
        assert_eq!(draft.reusable(), Some(&made));
        // A catalog without it means someone removed it: make a new one.
        draft.forget_unlisted(&[ProjectId::new()]);
        assert_eq!(draft.reusable(), None);
    }

    #[test]
    fn steps_never_force_and_commit_everything() {
        assert_eq!(
            Step::Push.action(),
            GitAction::Push {
                set_upstream: false
            }
        );
        assert_eq!(
            Step::Commit("m".into()).action(),
            GitAction::Commit {
                message: "m".into(),
                stage_all: true
            }
        );
    }
}
