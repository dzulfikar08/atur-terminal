//! The new-thread screen: before the first prompt the composer sits in the
//! middle of the pane under `What should we build in <project>?`, with the
//! place the thread runs (checkout, branch) and its access under it, and a
//! floating project card in the corner. The first prompt returns the pane to
//! the transcript with the composer at the bottom.

use std::rc::Rc;

use gpui::{
    AnyElement, AppContext, Context, Corner, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, anchored, deferred,
    div, point, prelude::FluentBuilder, px,
};
use muxy_app_core::ProjectId;
use muxy_app_core::settings::{WorktreeLocation, WorktreeSettings};
use muxy_protocol::{GitBranch, GitFile, GitUpstreamStat};
use muxy_ui::components::{ButtonInteraction, IconGlyph};
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::draft_actions::{Checkout, CommitMode, DraftMenu};
use super::{Phase, ThreadView, ThreadViewEvent, agent_icon};
use crate::opener::FolderOpener;

/// The project card's width at normal size.
const CARD_WIDTH: f32 = 280.0;
/// Panes at least this wide (at normal size) open the card on their own.
const CARD_FITS: f32 = 1100.0;
/// ...and at least this tall.
const CARD_FITS_HEIGHT: f32 = 600.0;

/// What a composer holds: its text, images and quotes with their comments.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Carry {
    pub(crate) text: String,
    pub(crate) images: Vec<muxy_protocol::PromptImage>,
    /// Each quote's text and comment.
    pub(crate) quotes: Vec<(String, String)>,
}

impl Carry {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.images.is_empty() && self.quotes.is_empty()
    }
}

/// The project card's state: `None` follows the pane's width until the
/// header button decides.
#[derive(Default)]
pub(super) struct ProjectCard {
    open: Option<bool>,
}

/// What a folder's uncommitted changes add up to.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Changes {
    pub(crate) files: usize,
    pub(crate) added: u64,
    pub(crate) removed: u64,
}

impl Changes {
    /// The totals of `files`, or `None` when nothing changed.
    pub(crate) fn of(files: &[GitFile]) -> Option<Self> {
        (!files.is_empty()).then(|| Self {
            files: files.len(),
            added: files.iter().filter_map(|file| file.added).sum(),
            removed: files.iter().filter_map(|file| file.removed).sum(),
        })
    }
}

/// What the project's repository offers a new thread to choose from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RepoState {
    pub(crate) branches: Vec<GitBranch>,
    /// The branch the current one tracks, such as `origin/main`.
    pub(crate) tracking: Option<String>,
    /// Commits the current branch has that its upstream lacks.
    pub(crate) ahead: u64,
    /// Files with uncommitted changes.
    pub(crate) uncommitted: u32,
    /// The commits of the current branch against its upstream, or the
    /// remote's default branch: `None` until read, or when nothing is there
    /// to compare with (also from a server that can't tell).
    pub(crate) vs_upstream: Option<GitUpstreamStat>,
    /// What went wrong reading `vs_upstream`, when the server tried.
    pub(crate) upstream_error: Option<String>,
    /// The `origin` remote's URL, when the repository has one and the server
    /// told.
    pub(crate) remote_url: Option<String>,
}

/// Where a worktree for a new thread goes, as the settings choose.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorktreePlan {
    /// Only the default location of the settings is kept.
    pub(crate) settings: WorktreeSettings,
    /// The location this project's own preference chose.
    pub(crate) location: WorktreeLocation,
    pub(crate) project_name: String,
    pub(crate) project_directory: std::path::PathBuf,
    /// The home folder of the project's computer, when it is not this one.
    pub(crate) home: Option<std::path::PathBuf>,
}

impl WorktreePlan {
    /// The folder of the worktree for `branch`.
    pub(crate) fn directory(&self, branch: &str) -> Result<std::path::PathBuf, String> {
        self.settings
            .directory_in(
                &self.project_name,
                &self.project_directory,
                &self.location,
                branch,
                branch,
                self.home.as_deref(),
            )
            .map_err(|error| error.to_string())
    }
}

/// What a new-thread screen offers beyond where the thread runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DraftPlace {
    /// The project worktrees are made under: the top-level one. Commits,
    /// pushes and branch changes go to the pane's own project instead.
    pub(crate) root: ProjectId,
    /// The project is its computer's Home, which is as far from a project
    /// as a thread gets.
    pub(crate) is_home: bool,
    /// `None` while Git has not answered, or when the folder is no repository.
    pub(crate) repo: Option<RepoState>,
    pub(crate) worktree: Option<WorktreePlan>,
    /// The worktrees the project's catalog lists under `root`.
    pub(crate) worktrees: Vec<ProjectId>,
    /// The apps the folder opens in, which suit the computer it is on.
    pub(crate) openers: Vec<FolderOpener>,
    /// The app Open in used last.
    pub(crate) opener: Option<String>,
}

impl DraftPlace {
    /// The app Open in uses: the one used last when it is still offered,
    /// else the first.
    pub(crate) fn chosen_opener(&self) -> Option<&FolderOpener> {
        self.opener
            .as_ref()
            .and_then(|id| self.openers.iter().find(|opener| opener.id == *id))
            .or_else(|| self.openers.first())
    }
}

/// Whether the card shows: the reader's choice, else whether the pane (of
/// `size` in points, 0 before it was drawn) is wide and tall enough for it
/// not to cover the heading.
fn card_open(choice: Option<bool>, size: (f32, f32), fits: (f32, f32)) -> bool {
    choice.unwrap_or(size.0 >= fits.0 && size.1 >= fits.1)
}

/// Stands for the project's name while the heading is translated, so the
/// name is cut out by its place, not by searching for it.
const NAME_MARK: &str = "\u{E000}";
/// The heading's English template, which a translation without the
/// placeholder gives way to.
const HEADING_ENGLISH: &str = "What should we build in %@?";

/// The heading cut around the project's name: what comes before, the name,
/// what follows. `marked` is the translated heading with [`NAME_MARK`] for
/// the name; when the translation left the name out, the English template
/// is used so the name is never dropped.
fn heading_parts(marked: &str, name: &str) -> (String, String, String) {
    let (before, after) = marked
        .split_once(NAME_MARK)
        .or_else(|| HEADING_ENGLISH.split_once("%@"))
        .unwrap_or((marked, ""));
    (before.to_owned(), name.to_owned(), after.to_owned())
}

impl ThreadView {
    pub(crate) fn is_draft(&self) -> bool {
        matches!(self.phase, Phase::Draft)
    }

    fn card_is_open(&self) -> bool {
        self.is_draft()
            && card_open(
                self.project_card.open,
                (self.diff_panel_width(), self.diff_panel_height()),
                (
                    self.metrics.scaled(CARD_FITS).into(),
                    self.metrics.scaled(CARD_FITS_HEIGHT).into(),
                ),
            )
    }

    fn toggle_project_card(&mut self, cx: &mut Context<Self>) {
        self.project_card.open = Some(!self.card_is_open());
        cx.notify();
    }

    pub(super) fn tooltip_for(
        &self,
        tip: SharedString,
    ) -> impl Fn(&mut Window, &mut gpui::App) -> gpui::AnyView + 'static {
        let theme = self.theme.clone();
        move |_, cx| {
            let (tip, theme) = (tip.clone(), theme.clone());
            cx.new(|_| {
                muxy_ui::components::Tooltip::new(
                    tip,
                    theme.raised(),
                    theme.fg,
                    theme.border,
                    theme.bg,
                )
            })
            .into()
        }
    }

    /// The header of a new thread: `<project> / New thread`, and the button
    /// that shows the project card.
    pub(super) fn draft_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let open = self.card_is_open();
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
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .text_size(metrics.font_emphasis())
                    .when_some(self.place.as_ref(), |row, place| {
                        row.child(IconGlyph::new(
                            Icon::Folder,
                            metrics.icon_md(),
                            theme.fg_muted,
                        ))
                        .child(
                            div()
                                .min_w(px(0.0))
                                .truncate()
                                .text_color(theme.fg_muted)
                                .child(SharedString::from(place.project.clone())),
                        )
                        .child(div().flex_none().text_color(theme.fg_dim).child("/"))
                    })
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg)
                            .child(tr!("New thread")),
                    ),
            )
            .child(self.icon_button(
                "thread-project-card-toggle",
                Icon::PanelRight,
                open,
                if open {
                    tr!("Hide project details")
                } else {
                    tr!("Show project details")
                },
                Self::toggle_project_card,
                cx,
            ))
            .into_any_element()
    }

    /// The heading, with the project's name in stronger weight.
    fn draft_heading(&self) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let heading = div()
            .max_w_full()
            .text_size(self.rel(26.0))
            .text_color(theme.fg);
        match self.place.as_ref() {
            Some(place) => {
                let marked = tr!("What should we build in %@?", NAME_MARK);
                let (before, name, after) = heading_parts(&marked, &place.project);
                heading
                    .child(SharedString::from(before))
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .child(SharedString::from(name)),
                    )
                    .child(SharedString::from(after))
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap_x(metrics.spacing2())
            }
            None => heading.child(tr!("What should we build?")),
        }
        .into_any_element()
    }

    /// What the message box holds.
    pub(crate) fn typed(&self, cx: &gpui::App) -> String {
        self.input.read(cx).text().to_owned()
    }

    /// Puts `text` in the message box.
    pub(crate) fn set_typed(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_text(text.to_owned(), cx));
    }

    /// Everything the composer holds, to move it to another draft.
    pub(crate) fn carry(&self, cx: &gpui::App) -> Carry {
        Carry {
            text: self.typed(cx),
            images: self.prompt_images(),
            quotes: self
                .quoted(cx)
                .into_iter()
                .map(|quote| (quote.text, quote.comment))
                .collect(),
        }
    }

    /// Puts what [`Self::carry`] took into this composer.
    pub(crate) fn restore(&mut self, carry: Carry, window: &mut Window, cx: &mut Context<Self>) {
        self.set_typed(&carry.text, cx);
        for image in carry.images {
            let picture = super::attachments::picture(&image);
            self.keep_attachment(image, picture);
        }
        for (text, comment) in carry.quotes {
            self.add_quote(text, window, cx);
            if let Some(quote) = self.quotes.last() {
                quote
                    .comment
                    .update(cx, |input, cx| input.set_text(comment, cx));
            }
        }
        cx.notify();
    }

    /// The place's extras, while this is a new thread.
    pub(super) fn draft_place(&self) -> Option<&DraftPlace> {
        self.place.as_ref()?.draft.as_ref()
    }

    /// The repository's state, once Git answered and the folder is one.
    pub(super) fn repo_state(&self) -> Option<&RepoState> {
        self.draft_place()?.repo.as_ref()
    }

    /// The branch the screen shows: the one a new worktree starts from, or
    /// the one checked out.
    fn shown_branch(&self) -> Option<String> {
        let current = self.place.as_ref().and_then(|place| place.branch.clone());
        match self.draft.checkout {
            Checkout::Current => current,
            Checkout::Worktree => self.draft.base.clone().or(current),
        }
    }

    /// The row under the composer: where the thread runs, its branch and
    /// its access.
    fn draft_context_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let size = self.rel(11.0);
        let item = |icon: Icon, label: SharedString| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(metrics.spacing2())
                .px(metrics.spacing4())
                .child(IconGlyph::new(icon, metrics.icon_xs(), theme.fg_dim))
                .child(label)
        };
        let checkout = if self.repo_state().is_some() {
            let (icon, label) = match self.draft.checkout {
                Checkout::Current => (Icon::Folder, tr!("Current checkout")),
                Checkout::Worktree => (Icon::Overlap, tr!("New worktree")),
            };
            self.draft_pill(
                DraftMenu::Checkout,
                Some(icon),
                label,
                Self::checkout_menu,
                (Corner::TopLeft, px(0.0)),
                cx,
            )
        } else {
            let checkout = item(Icon::Folder, tr!("Current checkout"));
            match self.place.as_ref() {
                Some(place) => checkout
                    .id("thread-checkout")
                    .debug_selector(|| "thread-checkout".into())
                    .tooltip(self.tooltip_for(SharedString::from(place.folder.clone())))
                    .into_any_element(),
                None => checkout.into_any_element(),
            }
        };
        let branch = self.shown_branch().map(|branch| {
            if self.repo_state().is_some() {
                self.draft_pill(
                    DraftMenu::Branch,
                    Some(Icon::GitBranch),
                    SharedString::from(branch),
                    Self::branch_menu,
                    (Corner::TopLeft, px(0.0)),
                    cx,
                )
            } else {
                item(Icon::GitBranch, SharedString::from(branch))
                    .min_w(px(0.0))
                    .truncate()
                    .into_any_element()
            }
        });
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(metrics.spacing4())
            .text_size(size)
            .text_color(theme.fg_muted)
            .child(checkout)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .children(branch)
                    .child(self.access_control(cx)),
            )
            .into_any_element()
    }

    /// "or start without a project", under the heading, which moves the new
    /// thread to its computer's Home project.
    fn draft_without_project(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.draft_place().filter(|draft| !draft.is_home)?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        Some(
            div()
                .id("thread-without-project")
                .debug_selector(|| "thread-without-project".into())
                .px(metrics.spacing4())
                .py(metrics.spacing1())
                .rounded(metrics.radius_md())
                .cursor_pointer()
                .text_size(self.rel(11.0))
                .text_color(theme.fg_muted)
                .hover(|style| style.bg(theme.hover).text_color(theme.fg))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ThreadViewEvent::StartWithoutProject)))
                .child(tr!("or start without a project"))
                .into_any_element(),
        )
    }

    /// The new-thread screen's body: the group in the middle and the card.
    pub(super) fn draft_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let metrics = &self.metrics;
        // The group is centered while it fits and scrolls when it does not,
        // so a short pane never pushes the heading or the send row away.
        div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .child(
                div()
                    .id("thread-draft-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .min_h_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(metrics.spacing4())
                            .py(metrics.spacing5())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(metrics.spacing2())
                                    .px(metrics.spacing9())
                                    .max_w_full()
                                    .child(self.draft_heading())
                                    .children(self.draft_without_project(cx)),
                            )
                            .child(self.composer(cx))
                            .child(self.column(self.draft_context_row(cx), px(0.0))),
                    ),
            )
            .when(self.card_is_open(), |body| {
                body.child(self.project_card(cx))
            })
            .into_any_element()
    }

    // --- Menus ---

    /// A muted button of the screen that opens `menu`, with a chevron. It
    /// opens `items` below it.
    #[allow(
        clippy::too_many_arguments,
        reason = "One button: what it opens, how it looks and where the menu goes"
    )]
    pub(super) fn draft_pill(
        &self,
        menu: DraftMenu,
        icon: Option<Icon>,
        label: SharedString,
        panel: impl FnOnce(&Self, &mut Context<Self>) -> AnyElement,
        anchor: (Corner, gpui::Pixels),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let open = self.draft.menu == Some(menu);
        let id = format!("thread-draft-{menu:?}").to_lowercase();
        let button = div()
            .id(SharedString::from(id.clone()))
            .debug_selector({
                let id = id.clone();
                move || id
            })
            .flex()
            .flex_none()
            .items_center()
            .gap(metrics.spacing2())
            .h(metrics.control_small())
            .px(metrics.spacing4())
            .rounded(metrics.radius_md())
            .cursor_pointer()
            .text_color(if open { theme.fg } else { theme.fg_muted })
            .when(open, |button| button.bg(theme.hover))
            .hover(|style| style.bg(theme.hover).text_color(theme.fg))
            .on_click(cx.listener(move |view, _, _, cx| view.toggle_draft_menu(menu, cx)))
            .children(icon.map(|icon| IconGlyph::new(icon, metrics.icon_xs(), theme.fg_dim)))
            .child(
                div()
                    .min_w(px(0.0))
                    .max_w(metrics.scaled(220.0))
                    .truncate()
                    .child(label),
            )
            .child(IconGlyph::new(
                Icon::ChevronDown,
                metrics.icon_xs(),
                theme.fg_muted,
            ));
        let mut wrapper = div().relative().flex_none().child(button);
        if open {
            wrapper = wrapper.child(self.draft_popover(panel(self, cx), anchor));
        }
        wrapper.into_any_element()
    }

    /// `panel` floating below its button.
    pub(super) fn draft_popover(
        &self,
        panel: AnyElement,
        (corner, x): (Corner, gpui::Pixels),
    ) -> AnyElement {
        let metrics = &self.metrics;
        deferred(
            anchored()
                .anchor(corner)
                .offset(point(x, metrics.control_small() + metrics.spacing2()))
                .snap_to_window_with_margin(px(8.0))
                .child(panel),
        )
        .with_priority(1)
        .into_any_element()
    }

    /// A menu of `rows`, with `footer` under them.
    pub(super) fn draft_menu_panel(
        &self,
        id: &str,
        rows: Vec<MenuRow>,
        footer: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id(SharedString::from(format!("{id}-menu")))
            .debug_selector({
                let id = format!("{id}-menu");
                move || id
            })
            .occlude()
            .flex()
            .flex_col()
            .min_w(metrics.scaled(220.0))
            .max_w(metrics.scaled(360.0))
            .max_h(metrics.scaled(360.0))
            .py(metrics.spacing2())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|view, _, _, cx| view.close_draft_menu(cx)))
            .child(
                div()
                    .id(SharedString::from(format!("{id}-rows")))
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .children(
                        rows.into_iter().enumerate().map(|(index, row)| {
                            self.menu_row(&format!("{id}-item-{index}"), row, cx)
                        }),
                    ),
            )
            .children(footer)
            .into_any_element()
    }

    pub(super) fn menu_row(&self, id: &str, row: MenuRow, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let MenuRow {
            label,
            detail,
            icon,
            checked,
            enabled,
            action,
        } = row;
        div()
            .id(SharedString::from(id.to_owned()))
            .debug_selector({
                let id = id.to_owned();
                move || id
            })
            .flex()
            .flex_none()
            .items_center()
            .gap(metrics.spacing4())
            .mx(metrics.spacing2())
            .px(metrics.spacing4())
            .py(metrics.spacing3())
            .rounded(metrics.radius_md())
            .text_size(metrics.font_body())
            .text_color(theme.fg)
            .when(enabled, |row| {
                row.cursor_pointer()
                    .hover(|style| style.bg(theme.hover))
                    .on_click(cx.listener(move |view, _, window, cx| action(view, window, cx)))
            })
            .when(!enabled, |row| row.opacity(0.5))
            .child(
                div()
                    .flex_none()
                    .w(metrics.icon_sm())
                    .when(checked, |slot| {
                        slot.child(IconGlyph::new(Icon::Check, metrics.icon_sm(), theme.accent))
                    })
                    .when(!checked && icon.is_some(), |slot| {
                        slot.children(
                            icon.map(|icon| {
                                IconGlyph::new(icon, metrics.icon_sm(), theme.fg_muted)
                            }),
                        )
                    }),
            )
            .child(div().flex_1().min_w(px(0.0)).truncate().child(label))
            .children(detail.map(|detail| {
                div()
                    .flex_none()
                    .text_size(metrics.font_footnote())
                    .text_color(theme.fg_dim)
                    .child(detail)
            }))
            .into_any_element()
    }

    fn checkout_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.draft.checkout;
        let can_branch = self
            .draft_place()
            .is_some_and(|draft| draft.worktree.is_some());
        let rows = vec![
            MenuRow {
                label: tr!("Current checkout"),
                detail: Some(tr!("Work in the project folder")),
                icon: Some(Icon::Folder),
                checked: current == Checkout::Current,
                enabled: true,
                action: Rc::new(|view, _, cx| view.choose_checkout(Checkout::Current, cx)),
            },
            MenuRow {
                label: tr!("New worktree"),
                detail: Some(if can_branch {
                    tr!("A new branch in its own folder")
                } else {
                    tr!("Not available here")
                }),
                icon: Some(Icon::Overlap),
                checked: current == Checkout::Worktree,
                enabled: can_branch,
                action: Rc::new(|view, _, cx| view.choose_checkout(Checkout::Worktree, cx)),
            },
        ];
        self.draft_menu_panel("thread-draft-checkout", rows, None, cx)
    }

    /// The branches of the repository: to switch to, or, for a new
    /// worktree, to start from.
    pub(super) fn branch_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let id = "thread-draft-branch";
        if let Some(branch) = self.draft.confirm.clone() {
            let name = branch.clone();
            return div()
                .id(SharedString::from(format!("{id}-confirm")))
                .occlude()
                .flex()
                .flex_col()
                .gap(metrics.spacing4())
                .p(metrics.spacing5())
                .max_w(metrics.scaled(300.0))
                .rounded(metrics.radius_lg())
                .border_1()
                .border_color(theme.border)
                .bg(theme.bg)
                .shadow_lg()
                .text_size(metrics.font_footnote())
                .on_mouse_down_out(cx.listener(|view, _, _, cx| view.close_draft_menu(cx)))
                .child(tr!("Uncommitted changes come along to %@.", &name))
                .child(
                    div()
                        .flex()
                        .gap(metrics.spacing3())
                        .child(
                            self.button(
                                "draft-switch",
                                tr!("Switch"),
                                true,
                                Self::confirm_switch,
                                cx,
                            )
                            .debug_selector(|| "thread-draft-switch".into()),
                        )
                        .child(self.button(
                            "draft-switch-cancel",
                            tr!("Cancel"),
                            false,
                            Self::close_draft_menu,
                            cx,
                        )),
                )
                .into_any_element();
        }
        let worktree = self.draft.checkout == Checkout::Worktree;
        let shown = self.shown_branch();
        let rows: Vec<MenuRow> = self
            .repo_state()
            .map(|repo| repo.branches.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|branch| {
                let name = branch.name.clone();
                let elsewhere = branch.checked_out && !branch.current;
                MenuRow {
                    label: SharedString::from(branch.name.clone()),
                    detail: if branch.default {
                        Some(tr!("Default"))
                    } else if elsewhere && !worktree {
                        Some(tr!("In another worktree"))
                    } else {
                        None
                    },
                    icon: Some(Icon::GitBranch),
                    checked: if worktree {
                        shown.as_deref() == Some(branch.name.as_str())
                    } else {
                        branch.current
                    },
                    // Git refuses a branch that another worktree has.
                    enabled: worktree || !elsewhere,
                    action: Rc::new(move |view, _, cx| view.choose_branch(&name, cx)),
                }
            })
            .collect();
        let footer = (!worktree).then(|| self.new_branch_footer(cx));
        self.draft_menu_panel(id, rows, footer, cx)
    }

    /// Under the branches: a row to make a new one, or its name field.
    fn new_branch_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let content = match &self.draft.creating {
            Some(new) => div()
                .mx(metrics.spacing4())
                .my(metrics.spacing2())
                .px(metrics.spacing4())
                .py(metrics.spacing2())
                .rounded(metrics.radius_md())
                .border_1()
                .border_color(theme.accent)
                .child(new.input.clone())
                .into_any_element(),
            None => self.menu_row(
                "thread-draft-branch-new",
                MenuRow {
                    label: tr!("New branch…"),
                    detail: None,
                    icon: Some(Icon::Plus),
                    checked: false,
                    enabled: true,
                    action: Rc::new(ThreadView::begin_new_branch),
                },
                cx,
            ),
        };
        div()
            .flex_none()
            .mt(metrics.spacing2())
            .pt(metrics.spacing2())
            .border_t_1()
            .border_color(theme.border)
            .child(content)
            .into_any_element()
    }

    // --- The card ---

    /// A row of the card that does something: its left part runs
    /// `on_click`, and `chevron` (a menu button) sits at its end.
    #[allow(
        clippy::too_many_arguments,
        reason = "One row: its look, what it does and the menu at its end"
    )]
    fn card_action(
        &self,
        id: &'static str,
        icon: Icon,
        label: SharedString,
        enabled: bool,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        menu: Option<(DraftMenu, MenuPanel)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let open = menu.is_some_and(|(menu, _)| self.draft.menu == Some(menu));
        div()
            .relative()
            .flex()
            .items_center()
            .px(metrics.spacing3())
            .child(
                div()
                    .id(id)
                    .debug_selector(|| id.into())
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .gap(metrics.spacing4())
                    .px(metrics.spacing3())
                    .py(metrics.spacing3())
                    .rounded(metrics.radius_md())
                    .text_size(metrics.font_footnote())
                    .text_color(theme.fg)
                    .when(enabled, |row| {
                        row.cursor_pointer()
                            .hover(|style| style.bg(theme.hover))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                on_click(view, window, cx);
                            }))
                    })
                    .when(!enabled, |row| row.opacity(0.5))
                    .child(IconGlyph::new(icon, metrics.icon_sm(), theme.fg_muted))
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(label)),
            )
            .children(menu.map(|(kind, panel)| {
                let chevron_id = format!("{id}-menu-button");
                let button = div()
                    .id(SharedString::from(chevron_id.clone()))
                    .debug_selector({
                        let id = chevron_id.clone();
                        move || id
                    })
                    .flex_none()
                    .size(metrics.control_small())
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(metrics.radius_md())
                    .cursor_pointer()
                    .when(open, |button| button.bg(theme.hover))
                    .hover(|style| style.bg(theme.hover))
                    .on_click(cx.listener(move |view, _, _, cx| view.toggle_draft_menu(kind, cx)))
                    .child(IconGlyph::new(
                        Icon::ChevronDown,
                        metrics.icon_xs(),
                        theme.fg_muted,
                    ));
                let mut wrapper = div().relative().flex_none().child(button);
                if open {
                    wrapper = wrapper.child(self.draft_popover(
                        panel(self, cx),
                        (Corner::TopRight, metrics.control_small()),
                    ));
                }
                wrapper
            }))
            .into_any_element()
    }

    /// "Open in `<editor>`", with the other apps a folder opens in.
    fn open_in_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let draft = self.draft_place()?;
        let chosen = draft.chosen_opener()?;
        let id = chosen.id.clone();
        let many = draft.openers.len() > 1;
        Some(self.card_action(
            "thread-open-in",
            Icon::ExternalLink,
            tr!("Open in %@", &chosen.name),
            true,
            move |_, _, cx| cx.emit(ThreadViewEvent::OpenIn(id.clone())),
            many.then_some((DraftMenu::Opener, Self::opener_menu as MenuPanel)),
            cx,
        ))
    }

    pub(super) fn opener_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = self.draft_place() else {
            return div().into_any_element();
        };
        let chosen = draft.chosen_opener().map(|opener| opener.id.clone());
        let rows = draft
            .openers
            .iter()
            .map(|opener| {
                let id = opener.id.clone();
                MenuRow {
                    label: SharedString::from(opener.name.clone()),
                    detail: None,
                    icon: None,
                    checked: chosen.as_deref() == Some(opener.id.as_str()),
                    enabled: true,
                    action: Rc::new(move |view, _, cx| {
                        view.close_draft_menu(cx);
                        cx.emit(ThreadViewEvent::OpenIn(id.clone()));
                    }),
                }
            })
            .collect();
        self.draft_menu_panel("thread-draft-opener", rows, None, cx)
    }

    /// "Commit & push", with Commit and Push on its menu, and the form for
    /// the message of a commit.
    fn commit_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(repo) = self.repo_state() else {
            return Vec::new();
        };
        let can_commit = repo.uncommitted > 0 && !self.draft.working;
        let mut rows = vec![self.card_action(
            "thread-commit",
            Icon::ArrowUpCircle,
            if self.draft.working {
                tr!("Working…")
            } else {
                tr!("Commit & push")
            },
            can_commit,
            |view, window, cx| view.toggle_commit_form(CommitMode::CommitAndPush, window, cx),
            Some((DraftMenu::Commit, Self::commit_menu as MenuPanel)),
            cx,
        )];
        if let Some(form) = &self.draft.commit {
            rows.push(self.commit_form(form.mode, &form.input, cx));
        }
        if let Some((message, failed)) = self.draft_message() {
            let (theme, metrics) = (&self.theme, &self.metrics);
            rows.push(
                div()
                    .id("thread-draft-message")
                    .debug_selector(|| "thread-draft-message".into())
                    .mx(metrics.spacing5())
                    .mb(metrics.spacing2())
                    .text_size(metrics.font_caption())
                    .text_color(if failed { theme.danger } else { theme.fg_muted })
                    .child(message)
                    .into_any_element(),
            );
        }
        rows
    }

    pub(super) fn commit_form(
        &self,
        mode: CommitMode,
        input: &gpui::Entity<muxy_ui::text_input::TextInput>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .mx(metrics.spacing5())
            .mb(metrics.spacing3())
            .child(
                div()
                    .px(metrics.spacing4())
                    .py(metrics.spacing2())
                    .rounded(metrics.radius_md())
                    .border_1()
                    .border_color(theme.accent)
                    .child(muxy_ui::text_input::growing_input(input)),
            )
            .child(
                div().flex().justify_end().child(
                    self.button(
                        "draft-commit-submit",
                        match mode {
                            CommitMode::Commit => tr!("Commit"),
                            CommitMode::CommitAndPush => tr!("Commit & push"),
                        },
                        true,
                        Self::submit_commit,
                        cx,
                    )
                    .debug_selector(|| "thread-draft-commit-submit".into()),
                ),
            )
            .into_any_element()
    }

    pub(super) fn commit_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.commit_menu_rows();
        if rows.is_empty() {
            return div().into_any_element();
        }
        self.draft_menu_panel("thread-draft-commit", rows, None, cx)
    }

    /// Commit, Commit & push and Push, as the menus of the card and of a
    /// started thread's header list them. Empty until Git listed the
    /// repository.
    pub(super) fn commit_menu_rows(&self) -> Vec<MenuRow> {
        let Some(repo) = self.repo_state() else {
            return Vec::new();
        };
        let (can_commit, can_push) = (
            repo.uncommitted > 0,
            self.place
                .as_ref()
                .is_some_and(|place| place.branch.is_some()),
        );
        let open = self.draft.commit.as_ref().map(|form| form.mode);
        vec![
            MenuRow {
                label: tr!("Commit"),
                detail: (!can_commit).then(|| tr!("No changes")),
                icon: Some(Icon::GitMerge),
                checked: open == Some(CommitMode::Commit),
                enabled: can_commit,
                action: Rc::new(|view, window, cx| {
                    view.toggle_commit_form(CommitMode::Commit, window, cx);
                }),
            },
            MenuRow {
                label: tr!("Commit & push"),
                detail: (!can_commit).then(|| tr!("No changes")),
                icon: Some(Icon::ArrowUpCircle),
                checked: open == Some(CommitMode::CommitAndPush),
                enabled: can_commit,
                action: Rc::new(|view, window, cx| {
                    view.toggle_commit_form(CommitMode::CommitAndPush, window, cx);
                }),
            },
            MenuRow {
                label: tr!("Push"),
                detail: (!can_push).then(|| tr!("No branch")),
                icon: Some(Icon::ArrowUp),
                checked: false,
                enabled: can_push && !self.draft.working,
                action: Rc::new(|view, _, cx| view.push_branch(cx)),
            },
        ]
    }

    /// The floating card in the corner: the computer, its folder, branch
    /// and changes, and what to do with them.
    #[allow(
        clippy::too_many_lines,
        reason = "One card of rows, read top to bottom"
    )]
    fn project_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let place = self.place.as_ref();
        let row = || {
            div()
                .flex()
                .items_center()
                .gap(metrics.spacing4())
                .px(metrics.spacing5())
                .py(metrics.spacing3())
                .min_w(px(0.0))
                .text_size(metrics.font_footnote())
                .text_color(theme.fg)
        };
        let divider = || {
            div()
                .mx(metrics.spacing4())
                .my(metrics.spacing2())
                .h(px(1.0))
                .bg(theme.border)
        };
        let machine = place.map_or_else(
            || tr!("This computer").to_string(),
            |place| place.machine.clone(),
        );
        let local = place.is_some_and(|place| place.local);
        let this = cx.entity().downgrade();
        let branch = self.place.as_ref().and_then(|place| place.branch.clone());
        let repo = self.repo_state();
        let vs_upstream = repo
            .and_then(|repo| repo.vs_upstream.as_ref())
            .filter(|stat| stat.files > 0);
        let upstream_error = repo.and_then(|repo| repo.upstream_error.clone());
        div()
            .id("thread-project-card")
            .debug_selector(|| "thread-project-card".into())
            .occlude()
            .absolute()
            .top(metrics.spacing5())
            .right(metrics.spacing5())
            .w(metrics.scaled(CARD_WIDTH))
            .max_w_full()
            .flex()
            .flex_col()
            .py(metrics.spacing2())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.raised())
            .shadow_lg()
            .child(
                row()
                    .child(IconGlyph::new(Icon::Cpu, metrics.icon_sm(), theme.fg_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(SharedString::from(machine)),
                    )
                    .when(local, |row| {
                        row.child(
                            div()
                                .id("thread-reveal-folder")
                                .debug_selector(|| "thread-reveal-folder".into())
                                .flex_none()
                                .cursor_pointer()
                                .p(metrics.spacing1())
                                .rounded(metrics.radius_sm())
                                .hover(|style| style.bg(theme.hover))
                                .tooltip(self.tooltip_for(crate::opener::reveal_label()))
                                .button_interaction(move |_, _, cx| {
                                    let _ = this.update(cx, |_, cx| {
                                        cx.emit(ThreadViewEvent::RevealFolder);
                                    });
                                })
                                .child(IconGlyph::new(
                                    Icon::Folder,
                                    metrics.icon_sm(),
                                    theme.fg_muted,
                                )),
                        )
                    }),
            )
            .children(self.open_in_row(cx))
            .when(branch.is_some(), |card| card.child(divider()))
            .when_some(branch, |card, branch| {
                if repo.is_some() {
                    card.child(div().px(metrics.spacing3()).child(self.draft_pill(
                        DraftMenu::CardBranch,
                        Some(Icon::GitBranch),
                        SharedString::from(self.shown_branch().unwrap_or(branch)),
                        Self::branch_menu,
                        (Corner::TopRight, px(0.0)),
                        cx,
                    )))
                } else {
                    card.child(
                        row()
                            .child(IconGlyph::new(
                                Icon::GitBranch,
                                metrics.icon_sm(),
                                theme.fg_muted,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .child(SharedString::from(branch)),
                            ),
                    )
                }
            })
            .when_some(vs_upstream, |card, stat| {
                card.child(self.stat_row(
                    "thread-vs-upstream",
                    tr!("Changes vs %@", &stat.reference),
                    stat.files as usize,
                    stat.additions,
                    stat.deletions,
                ))
            })
            .when_some(upstream_error, |card, error| {
                card.child(
                    div()
                        .id("thread-upstream-error")
                        .debug_selector(|| "thread-upstream-error".into())
                        .px(metrics.spacing5())
                        .py(metrics.spacing3())
                        .truncate()
                        .text_size(metrics.font_footnote())
                        .text_color(theme.fg_muted)
                        .tooltip(self.tooltip_for(SharedString::from(error)))
                        .child(tr!("Couldn't compare with upstream")),
                )
            })
            .when_some(place.and_then(|place| place.changes), |card, changes| {
                card.child(self.stat_row(
                    "thread-uncommitted",
                    tr!("Uncommitted changes"),
                    changes.files,
                    changes.added,
                    changes.removed,
                ))
            })
            .children(self.commit_rows(cx))
            .into_any_element()
    }

    /// A row of the card that adds a set of changes up: `N files +X −Y`.
    fn stat_row(
        &self,
        id: &'static str,
        label: SharedString,
        files: usize,
        added: u64,
        removed: u64,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id(id)
            .debug_selector(|| id.into())
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .px(metrics.spacing5())
            .py(metrics.spacing3())
            .min_w(px(0.0))
            .text_size(metrics.font_footnote())
            .text_color(theme.fg)
            .child(IconGlyph::new(
                Icon::GitPullRequest,
                metrics.icon_sm(),
                theme.fg_muted,
            ))
            .child(div().flex_1().min_w(px(0.0)).truncate().child(label))
            .child(
                div()
                    .flex_none()
                    .text_color(theme.fg_muted)
                    .child(tr!("%lld files", super::count(files))),
            )
            .child(
                div()
                    .text_color(theme.diff_add)
                    .child(SharedString::from(format!("+{added}"))),
            )
            .child(
                div()
                    .text_color(theme.diff_remove)
                    .child(SharedString::from(format!("\u{2212}{removed}"))),
            )
            .into_any_element()
    }
}

/// What choosing a menu row does.
pub(super) type MenuAction = Rc<dyn Fn(&mut ThreadView, &mut Window, &mut Context<ThreadView>)>;

/// Draws the panel a card row's menu opens.
pub(super) type MenuPanel = fn(&ThreadView, &mut Context<ThreadView>) -> AnyElement;

/// One row of a menu of the new-thread screen.
pub(super) struct MenuRow {
    pub(super) label: SharedString,
    pub(super) detail: Option<SharedString>,
    pub(super) icon: Option<Icon>,
    pub(super) checked: bool,
    pub(super) enabled: bool,
    pub(super) action: MenuAction,
}

#[cfg(test)]
mod tests {
    use super::*;
    use muxy_protocol::ServerPath;

    fn file(added: Option<u64>, removed: Option<u64>) -> GitFile {
        GitFile {
            path: ServerPath(b"a".to_vec()),
            original_path: None,
            index: b' ',
            worktree: b'M',
            added,
            removed,
        }
    }

    #[test]
    fn changes_add_up_and_skip_files_without_counts() {
        assert_eq!(Changes::of(&[]), None);
        assert_eq!(
            Changes::of(&[
                file(Some(3), Some(1)),
                file(None, None),
                file(Some(2), None)
            ]),
            Some(Changes {
                files: 3,
                added: 5,
                removed: 1
            })
        );
    }

    #[test]
    fn the_card_follows_the_pane_until_the_reader_chooses() {
        let fits = (1100.0, 600.0);
        assert!(
            !card_open(None, (0.0, 0.0), fits),
            "closed before the first draw"
        );
        assert!(!card_open(None, (900.0, 900.0), fits));
        assert!(card_open(None, (1400.0, 900.0), fits));
        assert!(
            !card_open(None, (1400.0, 400.0), fits),
            "a short pane would have the card over the heading"
        );
        assert!(!card_open(Some(false), (1400.0, 900.0), fits));
        assert!(card_open(Some(true), (600.0, 300.0), fits));
    }

    #[test]
    fn the_heading_bolds_the_substituted_name_not_a_matching_word() {
        let marked = format!("What should we build in {NAME_MARK}?");
        for name in ["build", "What", "atur", "%@", "100%", "?"] {
            assert_eq!(
                heading_parts(&marked, name),
                (
                    "What should we build in ".to_owned(),
                    name.to_owned(),
                    "?".to_owned()
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn a_translation_without_the_placeholder_keeps_the_name() {
        assert_eq!(
            heading_parts("Was bauen wir?", "atur"),
            (
                "What should we build in ".to_owned(),
                "atur".to_owned(),
                "?".to_owned()
            )
        );
        let reordered = format!("{NAME_MARK}: was bauen wir?");
        assert_eq!(
            heading_parts(&reordered, "atur"),
            (
                String::new(),
                "atur".to_owned(),
                ": was bauen wir?".to_owned()
            )
        );
    }

    // --- The screen as drawn ---

    use super::super::Place;
    use super::super::header::Fit;
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use muxy_app_core::{ServerId, ThreadPane};
    use muxy_protocol::AgentProvider;
    use muxy_ui::theme::{Metrics, Theme};
    use std::cell::RefCell;

    const CODE: &str = "com.microsoft.VSCode";
    const FILES: &str = "com.apple.finder";

    fn opener(id: &str, name: &str) -> FolderOpener {
        FolderOpener {
            id: id.into(),
            name: name.into(),
            remote_scheme: None,
        }
    }

    fn place(uncommitted: u32, worktree: bool) -> Place {
        let branch = |name: &str, current: bool, checked_out: bool| GitBranch {
            name: name.into(),
            current,
            checked_out,
            default: name == "main",
        };
        Place {
            project: "atur".into(),
            folder: "~/code/atur".into(),
            branch: Some("main".into()),
            machine: "This computer".into(),
            local: true,
            git_project: None,
            changes: Changes::of(&[]).or((uncommitted > 0).then_some(Changes {
                files: 2,
                added: 4,
                removed: 1,
            })),
            draft: Some(DraftPlace {
                root: ProjectId::new(),
                is_home: false,
                repo: Some(RepoState {
                    branches: vec![
                        branch("main", true, true),
                        branch("feature", false, false),
                        branch("other", false, true),
                    ],
                    tracking: Some("origin/main".into()),
                    ahead: 0,
                    uncommitted,
                    vs_upstream: Some(GitUpstreamStat {
                        reference: "origin/main".into(),
                        files: 3,
                        additions: 90,
                        deletions: 12,
                    }),
                    upstream_error: None,
                    remote_url: None,
                }),
                worktrees: Vec::new(),
                worktree: worktree.then(|| WorktreePlan {
                    settings: WorktreeSettings::default(),
                    location: WorktreeLocation::default(),
                    project_name: "atur".into(),
                    project_directory: "/code/atur".into(),
                    home: None,
                }),
                openers: vec![opener(CODE, "VS Code"), opener(FILES, "File manager")],
                opener: None,
            }),
        }
    }

    fn window(
        cx: &mut TestAppContext,
        place: Place,
    ) -> (Entity<ThreadView>, &mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/code/atur"),
                ThreadPane::new(AgentProvider::Codex),
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update(cx, |view, cx| {
            view.project_card.open = Some(true);
            view.set_place(Some(place), cx);
        });
        (view, cx)
    }

    fn redraw(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        redraw(cx);
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        redraw(cx);
    }

    fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
        redraw(cx);
        cx.debug_bounds(selector).is_some()
    }

    /// What the screen tells the app, as it happens.
    fn events(view: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Rc<RefCell<Vec<String>>> {
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = Rc::clone(&log);
        cx.update(|_, cx| {
            cx.subscribe(view, move |_, event: &ThreadViewEvent, _| {
                let line = match event {
                    ThreadViewEvent::OpenIn(id) => format!("open-in {id}"),
                    ThreadViewEvent::OpenLink(url) => format!("link {url}"),
                    ThreadViewEvent::StartWithoutProject => "without-project".to_owned(),
                    _ => return,
                };
                sink.borrow_mut().push(line);
            })
            .detach();
        });
        log
    }

    fn failure(view: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, _| view.draft.failure.clone())
    }

    #[gpui::test]
    fn the_card_and_the_row_offer_what_the_repository_has(cx: &mut TestAppContext) {
        let (_, cx) = window(cx, place(2, true));
        for selector in [
            "thread-draft-checkout",
            "thread-draft-branch",
            "thread-draft-cardbranch",
            "thread-open-in",
            "thread-vs-upstream",
            "thread-uncommitted",
            "thread-commit",
            "thread-without-project",
        ] {
            assert!(shown(cx, selector), "{selector}");
        }
    }

    // GPUI keeps the bounds of elements once drawn, so each case that leaves
    // something out gets a window of its own.
    #[gpui::test]
    fn nothing_to_compare_nothing_to_commit_and_home_leave_their_rows_out(cx: &mut TestAppContext) {
        let mut quiet = place(0, false);
        if let Some(draft) = quiet.draft.as_mut() {
            draft.is_home = true;
            if let Some(repo) = draft.repo.as_mut() {
                repo.vs_upstream = Some(GitUpstreamStat {
                    reference: "origin/main".into(),
                    files: 0,
                    additions: 0,
                    deletions: 0,
                });
            }
        }
        let (_, cx) = window(cx, quiet);
        assert!(shown(cx, "thread-open-in"));
        assert!(!shown(cx, "thread-vs-upstream"));
        assert!(!shown(cx, "thread-uncommitted"));
        assert!(!shown(cx, "thread-without-project"));
    }

    #[gpui::test]
    fn a_folder_that_is_no_repository_keeps_the_plain_labels(cx: &mut TestAppContext) {
        let mut plain = place(0, false);
        if let Some(draft) = plain.draft.as_mut() {
            draft.repo = None;
        }
        let (_, cx) = window(cx, plain);
        assert!(!shown(cx, "thread-draft-checkout"));
        assert!(!shown(cx, "thread-draft-branch"));
        assert!(!shown(cx, "thread-commit"));
        assert!(shown(cx, "thread-checkout"));
    }

    #[gpui::test]
    fn a_new_worktree_is_chosen_from_the_checkout_menu_when_the_project_allows_it(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = window(cx, place(0, false));
        click(cx, "thread-draft-checkout");
        click(cx, "thread-draft-checkout-item-1");
        view.read_with(cx, |view, _| {
            assert_eq!(view.draft.checkout, Checkout::Current, "refused: no plan");
        });
        view.update(cx, |view, cx| view.set_place(Some(place(0, true)), cx));
        click(cx, "thread-draft-checkout");
        click(cx, "thread-draft-checkout-item-1");
        view.read_with(cx, |view, _| {
            assert_eq!(view.draft.checkout, Checkout::Worktree);
            assert_eq!(view.draft.menu, None, "the menu closed");
        });
    }

    #[gpui::test]
    fn switching_branches_asks_first_when_changes_would_come_along(cx: &mut TestAppContext) {
        let (view, cx) = window(cx, place(2, true));
        click(cx, "thread-draft-branch");
        // A branch another worktree has can't be switched to.
        click(cx, "thread-draft-branch-item-2");
        view.read_with(cx, |view, _| assert_eq!(view.draft.confirm, None));
        click(cx, "thread-draft-branch-item-1");
        view.read_with(cx, |view, _| {
            assert_eq!(view.draft.confirm.as_deref(), Some("feature"));
        });
        assert_eq!(failure(&view, cx), None, "nothing ran yet");
        // Confirmed, it runs, here with no connection to run on: said, not silent.
        click(cx, "thread-draft-switch");
        assert!(
            failure(&view, cx).is_some_and(|text| text.contains("connected")),
            "{:?}",
            failure(&view, cx)
        );

        // A clean tree switches without asking.
        view.update(cx, |view, cx| {
            view.draft.failure = None;
            view.set_place(Some(place(0, true)), cx);
        });
        click(cx, "thread-draft-branch");
        click(cx, "thread-draft-branch-item-1");
        view.read_with(cx, |view, _| assert_eq!(view.draft.confirm, None));
        assert!(failure(&view, cx).is_some(), "it went for the server");
    }

    #[gpui::test]
    fn for_a_new_worktree_the_branch_menu_picks_its_base(cx: &mut TestAppContext) {
        let (view, cx) = window(cx, place(2, true));
        view.update(cx, |view, cx| view.choose_checkout(Checkout::Worktree, cx));
        click(cx, "thread-draft-branch");
        // Even a branch another worktree has can be a base.
        click(cx, "thread-draft-branch-item-2");
        view.read_with(cx, |view, _| {
            assert_eq!(view.draft.base.as_deref(), Some("other"));
            assert_eq!(view.draft.confirm, None);
            assert_eq!(view.shown_branch().as_deref(), Some("other"));
        });
        assert_eq!(failure(&view, cx), None, "no Git request was made");
    }

    #[gpui::test]
    fn committing_needs_a_message_and_a_connection_and_says_so(cx: &mut TestAppContext) {
        let (view, cx) = window(cx, place(2, true));
        click(cx, "thread-commit");
        view.read_with(cx, |view, _| {
            let form = view.draft.commit.as_ref().expect("the form");
            assert_eq!(form.mode, CommitMode::CommitAndPush);
        });
        click(cx, "thread-draft-commit-submit");
        assert_eq!(
            failure(&view, cx),
            Some(tr!("Enter a commit message.").to_string())
        );
        assert!(shown(cx, "thread-draft-message"));
        view.update(cx, |view, cx| {
            let input = view.draft.commit.as_ref().expect("form").input.clone();
            input.update(cx, |input, cx| input.set_text("Fix the build", cx));
        });
        click(cx, "thread-draft-commit-submit");
        assert!(
            failure(&view, cx).is_some_and(|text| text.contains("connected")),
            "no connection to commit on"
        );

        // The menu picks Commit alone, and Push needs no message.
        click(cx, "thread-commit-menu-button");
        click(cx, "thread-draft-commit-item-0");
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.draft.commit.as_ref().map(|form| form.mode),
                Some(CommitMode::Commit)
            );
            assert_eq!(view.draft.menu, None);
        });
        view.update(cx, |view, _| view.draft.failure = None);
        click(cx, "thread-commit-menu-button");
        click(cx, "thread-draft-commit-item-2");
        assert!(failure(&view, cx).is_some(), "Push went for the server");
    }

    #[gpui::test]
    fn nothing_to_commit_leaves_commit_unavailable_but_push_open(cx: &mut TestAppContext) {
        let (view, cx) = window(cx, place(0, true));
        click(cx, "thread-commit");
        view.read_with(cx, |view, _| assert!(view.draft.commit.is_none()));
        click(cx, "thread-commit-menu-button");
        click(cx, "thread-draft-commit-item-1");
        view.read_with(cx, |view, _| assert!(view.draft.commit.is_none()));
    }

    #[gpui::test]
    fn open_in_uses_the_last_app_and_the_menu_picks_another(cx: &mut TestAppContext) {
        let (view, cx) = window(cx, place(0, true));
        let log = events(&view, cx);
        click(cx, "thread-open-in");
        click(cx, "thread-open-in-menu-button");
        click(cx, "thread-draft-opener-item-1");
        view.update(cx, |view, cx| {
            let mut remembered = place(0, true);
            if let Some(draft) = remembered.draft.as_mut() {
                draft.opener = Some(FILES.into());
            }
            view.set_place(Some(remembered), cx);
        });
        click(cx, "thread-open-in");
        click(cx, "thread-without-project");
        assert_eq!(
            *log.borrow(),
            [
                format!("open-in {CODE}"),
                format!("open-in {FILES}"),
                format!("open-in {FILES}"),
                "without-project".to_owned(),
            ]
        );
    }

    #[test]
    fn open_in_falls_back_to_the_first_app_when_the_last_is_gone() {
        let mut draft = place(0, false).draft.expect("extras");
        assert_eq!(draft.chosen_opener().map(|o| o.id.as_str()), Some(CODE));
        draft.opener = Some(FILES.into());
        assert_eq!(draft.chosen_opener().map(|o| o.id.as_str()), Some(FILES));
        draft.opener = Some("com.removed.Editor".into());
        assert_eq!(draft.chosen_opener().map(|o| o.id.as_str()), Some(CODE));
        draft.openers.clear();
        assert_eq!(draft.chosen_opener(), None);
    }

    #[test]
    fn a_worktree_plan_follows_the_settings_and_the_computers_home() {
        let mut plan = place(0, true)
            .draft
            .and_then(|draft| draft.worktree)
            .expect("plan");
        plan.home = Some("/home/ada".into());
        plan.settings.default_location.parent_path = "~/trees".into();
        assert_eq!(
            plan.directory("atur-fix"),
            Ok("/home/ada/trees/atur/atur-fix".into())
        );
        plan.location.path_template = "no-branch".into();
        assert!(
            plan.directory("atur-fix").is_err(),
            "a template needs {{branch}}"
        );
    }

    // --- A started thread's header ---

    /// A thread that started and sits in a window `width` points wide.
    fn started(
        cx: &mut TestAppContext,
        place: Place,
        state: muxy_protocol::AgentState,
        width: f32,
    ) -> (Entity<ThreadView>, &mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut config = ThreadPane::new(AgentProvider::Codex);
            config.session = muxy_protocol::SessionId::new(3);
            ThreadView::new(
                ServerId::local(),
                ProjectId::new(),
                std::path::Path::new("/code/atur"),
                config,
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                cx,
            )
        });
        view.update(cx, |view, cx| {
            view.opened(super::super::tests::opened(Vec::new(), None, Vec::new()));
            if let Some(info) = view.info.as_mut() {
                info.state = state;
            }
            view.set_place(Some(place), cx);
        });
        cx.simulate_resize(gpui::size(px(width), px(700.0)));
        redraw(cx);
        (view, cx)
    }

    fn on_github(mut place: Place) -> Place {
        if let Some(repo) = place.draft.as_mut().and_then(|draft| draft.repo.as_mut()) {
            repo.remote_url = Some("git@github.com:acme/atur.git".into());
        }
        place
    }

    fn double_click(cx: &mut VisualTestContext, selector: &'static str) {
        redraw(cx);
        let position = cx.debug_bounds(selector).expect(selector).center();
        for count in 1..=2 {
            cx.simulate_event(gpui::MouseDownEvent {
                position,
                button: gpui::MouseButton::Left,
                click_count: count,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                position,
                button: gpui::MouseButton::Left,
                click_count: count,
                ..Default::default()
            });
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_wide_header_offers_branch_open_in_git_and_the_diff_with_its_count(
        cx: &mut TestAppContext,
    ) {
        let (_, cx) = started(
            cx,
            on_github(place(2, false)),
            muxy_protocol::AgentState::Idle,
            1400.0,
        );
        for selector in [
            "thread-title",
            "thread-draft-branch",
            "thread-open-in",
            "thread-open-in-menu",
            "thread-git",
            "thread-diff-toggle",
            "thread-diff-count",
            "thread-more",
        ] {
            assert!(shown(cx, selector), "{selector}");
        }
        // The new-thread card is not part of a started thread.
        assert!(!shown(cx, "thread-project-card"));
    }

    #[gpui::test]
    fn a_narrow_header_folds_open_in_into_the_menu(cx: &mut TestAppContext) {
        let (view, cx) = started(
            cx,
            on_github(place(2, false)),
            muxy_protocol::AgentState::Idle,
            520.0,
        );
        assert!(shown(cx, "thread-title"));
        // The pane was measured: what the width folds away is in the menu.
        assert_eq!(view.read_with(cx, |view, _| view.fit()), Fit::Narrow);
        assert!(shown(cx, "thread-git"));
        assert!(shown(cx, "thread-more"));
        click(cx, "thread-more");
        // Rename, Open in <editor>, Open in Terminal (not ready: no session
        // yet, so greyed out but listed).
        assert!(shown(cx, "thread-more-item-0"));
        assert!(shown(cx, "thread-more-item-1"));
        assert!(shown(cx, "thread-more-item-2"));
        assert!(!shown(cx, "thread-more-item-3"));
        let events = events(&view, cx);
        click(cx, "thread-more-item-1");
        assert_eq!(*events.borrow(), [format!("open-in {CODE}")]);
    }

    #[gpui::test]
    fn the_branch_can_not_be_switched_while_the_agent_works(cx: &mut TestAppContext) {
        let (view, cx) = started(
            cx,
            place(2, false),
            muxy_protocol::AgentState::Working,
            1400.0,
        );
        assert!(!shown(cx, "thread-draft-branch"));
        assert!(shown(cx, "thread-branch"));
        // Even asked directly (a menu left open as the turn began), nothing
        // is switched or confirmed.
        view.update(cx, |view, cx| {
            view.choose_branch("feature", cx);
            assert_eq!(view.draft.confirm, None);
            assert!(!view.draft.working);
        });
        view.update(cx, |view, cx| {
            if let Some(info) = view.info.as_mut() {
                info.state = muxy_protocol::AgentState::Idle;
            }
            cx.notify();
        });
        assert!(shown(cx, "thread-draft-branch"));
        view.update(cx, |view, cx| {
            view.choose_branch("feature", cx);
            assert_eq!(view.draft.confirm.as_deref(), Some("feature"));
        });
    }

    #[gpui::test]
    fn create_pr_opens_the_compare_page_and_is_left_out_for_unknown_hosts(cx: &mut TestAppContext) {
        let (view, cx) = started(
            cx,
            on_github(place(0, false)),
            muxy_protocol::AgentState::Idle,
            1400.0,
        );
        let events = events(&view, cx);
        click(cx, "thread-git");
        // Commit, Commit & push, Push, Create PR.
        assert!(shown(cx, "thread-git-item-3"));
        click(cx, "thread-git-item-3");
        assert_eq!(
            *events.borrow(),
            ["link https://github.com/acme/atur/compare/main?expand=1"]
        );

        let mut elsewhere = place(0, false);
        if let Some(repo) = elsewhere.draft.as_mut().and_then(|d| d.repo.as_mut()) {
            repo.remote_url = Some("git@git.example.org:acme/atur.git".into());
        }
        let (_, cx) = started(cx, elsewhere, muxy_protocol::AgentState::Idle, 1400.0);
        click(cx, "thread-git");
        assert!(shown(cx, "thread-git-item-2"));
        assert!(!shown(cx, "thread-git-item-3"));
    }

    #[gpui::test]
    fn the_title_is_renamed_by_double_click_and_escape_leaves_it_alone(cx: &mut TestAppContext) {
        use muxy_ui::text_input::InputEvent;
        let (view, cx) = started(cx, place(0, false), muxy_protocol::AgentState::Idle, 1400.0);
        assert!(!shown(cx, "thread-title-field"));
        double_click(cx, "thread-title");
        assert!(shown(cx, "thread-title-field"));
        let input = view.read_with(cx, |view, _| {
            view.renaming.as_ref().map(|rename| rename.input.clone())
        });
        let input = input.expect("the field");
        assert_eq!(
            input.read_with(cx, |input, _| input.text().to_owned()),
            "fix"
        );

        input.update(cx, |input, cx| {
            input.set_text("Something else", cx);
            cx.emit(InputEvent::Cancelled);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.renaming.is_none()));
        assert!(view.read_with(cx, |view, _| view.error.is_none()));
        assert_eq!(view.read_with(cx, |view, _| view.title()), "fix");

        // The same title back, or an empty one, sends nothing.
        for typed in ["fix", "   "] {
            view.update_in(cx, ThreadView::begin_rename);
            let input = view
                .read_with(cx, |view, _| {
                    view.renaming.as_ref().map(|r| r.input.clone())
                })
                .expect("the field");
            input.update(cx, |input, cx| {
                input.set_text(typed, cx);
                cx.emit(InputEvent::Submitted);
            });
            cx.run_until_parked();
            assert!(view.read_with(cx, |view, _| view.renaming.is_none()));
            assert!(
                view.read_with(cx, |view, _| view.error.is_none()),
                "{typed:?}"
            );
        }

        // A new title is sent: with no connection here that is said.
        view.update_in(cx, ThreadView::begin_rename);
        let input = view
            .read_with(cx, |view, _| {
                view.renaming.as_ref().map(|r| r.input.clone())
            })
            .expect("the field");
        input.update(cx, |input, cx| {
            input.set_text("Fix the login", cx);
            cx.emit(InputEvent::Submitted);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| {
            view.error
                .as_deref()
                .is_some_and(|error| error.contains("connected"))
        }));
    }

    #[gpui::test]
    fn git_actions_go_to_the_threads_worktree_project(cx: &mut TestAppContext) {
        let (view, cx) = started(cx, place(0, false), muxy_protocol::AgentState::Idle, 1400.0);
        let (own, worktree) = (ProjectId::new(), ProjectId::new());
        view.update(cx, |view, cx| {
            view.project = own;
            // Until the app tells, the pane's own project.
            assert_eq!(view.git_target(), own);
            let mut worktree_place = place(0, false);
            worktree_place.git_project = Some(worktree);
            view.set_place(Some(worktree_place), cx);
            assert_eq!(view.git_target(), worktree);
        });
    }
}
