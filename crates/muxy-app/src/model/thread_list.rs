//! The Threads sidebar's list: every agent thread of every server, as each
//! server last listed them, grouped as T3 Code groups its threads: cards on
//! top for threads that need you and idle ones not settled yet, folded
//! Working and Settled sections at the bottom. Settling is the user's choice
//! or three idle days, see [`super::settled_threads`].

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::{AppContext, Context};
use muxy_app_core::ServerId;
use muxy_app_core::settings::AppLayout;
use muxy_protocol::{AgentState, SessionId, ThreadListing};
use muxy_ui::tr;

use super::AppModel;
use super::settled_threads::{self, Marks};

/// How often the list is listed again while shown, besides after changes;
/// it also moves the ages on.
const REFRESH: Duration = Duration::from_secs(30);
/// The least time between two listings of a server, so a burst of changes
/// costs one listing.
const SPACING: Duration = Duration::from_secs(2);
/// How long a server whose listing failed is left alone.
const RETRY: Duration = Duration::from_secs(10);
/// How many settled threads are shown before "Show More".
pub(crate) const SETTLED_PAGE: usize = 100;

/// How long after the last settle or unsettle the marks are written.
const MARKS_SAVE_DELAY: Duration = Duration::from_millis(300);

/// Where the Threads sidebar puts a thread.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ThreadGroup {
    /// Waiting for an answer, or finished and not looked at yet: a card on top.
    NeedsYou,
    /// Idle and not settled: a card on top, after those that need you.
    Recent,
    /// A turn is running, or background work that the agent goes on after:
    /// the folded Working section.
    Working,
    /// Settled by the user or by resting: the folded Settled section.
    Settled,
}

/// Which cards of a section with `len` cards show, as positions in order:
/// an open section shows its first `limit` cards, a folded one none; the
/// open thread (`active`, a position) always shows, directly under the
/// header when the section is folded or after the others when it is past
/// `limit`.
pub(crate) fn section_picks(
    len: usize,
    open: bool,
    limit: usize,
    active: Option<usize>,
) -> Vec<usize> {
    let mut picks: Vec<usize> = if open {
        (0..len.min(limit)).collect()
    } else {
        Vec::new()
    };
    if let Some(active) = active.filter(|active| *active < len && !picks.contains(active)) {
        picks.push(active);
    }
    picks
}

impl ThreadGroup {
    /// The group of a thread in `state`, with background work or not, last active at `updated`, with the
    /// user's `mark` for it, at `now` (Unix milliseconds).
    pub(crate) fn place(
        state: AgentState,
        background: bool,
        updated: u64,
        mark: Option<settled_threads::Mark>,
        now: u64,
    ) -> Self {
        if state == AgentState::Working {
            Self::Working
        } else if settled_threads::settled(mark, state, updated, now) {
            Self::Settled
        } else if background && state != AgentState::Blocked {
            Self::Working
        } else if matches!(state, AgentState::Blocked | AgentState::Done) {
            Self::NeedsYou
        } else {
            Self::Recent
        }
    }
}

#[derive(Default)]
pub(crate) struct ThreadList {
    /// Each server's threads, as last listed.
    listed: HashMap<ServerId, Vec<ThreadListing>>,
    /// Servers being listed.
    listing: HashSet<ServerId>,
    /// Servers that changed while being listed, to list again.
    stale: HashSet<ServerId>,
    /// Whether the timer that lists again every [`REFRESH`] runs.
    ticking: bool,
    /// Groups the user opened (Settled) or closed (Working).
    toggled: HashSet<ThreadGroup>,
    /// When each server's latest listing started.
    started: HashMap<ServerId, Instant>,
    /// Servers waiting out [`SPACING`] before their next listing.
    delayed: HashSet<ServerId>,
    /// When each server's listing last failed.
    failed: HashMap<ServerId, Instant>,
    /// How many settled threads are shown, past [`SETTLED_PAGE`].
    pub(crate) settled_shown: usize,
    /// What the user settled or brought back; read when the list starts.
    marks: Option<Marks>,
    /// The write of the marks, waiting for the choices to stop.
    marks_save: Option<gpui::Task<()>>,
    /// Scroll of the cards on top.
    pub(crate) top_scroll: gpui::ScrollHandle,
    /// Scroll of the folded sections.
    pub(crate) sections_scroll: gpui::ScrollHandle,
    /// The open thread the lists were last scrolled to, and whether its card
    /// was on top (else in the sections), so they scroll only when that
    /// changes.
    #[allow(clippy::type_complexity)]
    pub(crate) scrolled_to: std::cell::Cell<Option<((ServerId, SessionId), bool)>>,
}

/// One thread of the Threads sidebar.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListedThread<'a> {
    pub(crate) server: ServerId,
    pub(crate) listing: &'a ThreadListing,
    pub(crate) group: ThreadGroup,
}

impl AppModel {
    fn threads_layout(&self) -> bool {
        self.appearance.layout == AppLayout::Threads
    }

    /// The servers whose threads the sidebar lists: those with a project on
    /// screen, while the Threads layout is chosen.
    pub(crate) fn thread_list_servers(&self) -> HashSet<ServerId> {
        if !self.threads_layout() {
            return HashSet::new();
        }
        self.state
            .projects()
            .iter()
            .map(|project| project.server_id)
            .filter(|server| self.ready(*server))
            .collect()
    }

    /// Lists the servers not listed yet, and keeps listing them again while
    /// the Threads layout is chosen.
    pub(super) fn sync_thread_list(&mut self, cx: &mut Context<Self>) {
        if !self.threads_layout() {
            return;
        }
        let servers = self.thread_list_servers();
        if self.threads.list.marks.is_none() {
            let path = self.settled_path();
            self.threads.list.marks = Some(Marks::load(&path));
        }
        let list = &mut self.threads.list;
        // A server that went away lists again when it is back; until then
        // its threads' states are unknown.
        list.listed.retain(|server, _| servers.contains(server));
        for server in servers {
            let list = &self.threads.list;
            let due = list
                .failed
                .get(&server)
                .is_none_or(|at| at.elapsed() >= RETRY);
            if due && !list.listed.contains_key(&server) {
                self.refresh_thread_list(server, cx);
            }
        }
        if !self.threads.list.ticking {
            self.threads.list.ticking = true;
            cx.spawn(async move |model, cx| {
                loop {
                    cx.background_executor().timer(REFRESH).await;
                    let ticking = model.update(cx, |model, cx| {
                        if !model.threads_layout() {
                            model.threads.list.ticking = false;
                            return false;
                        }
                        model.refresh_thread_lists(cx);
                        true
                    });
                    if !matches!(ticking, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// Lists every server's threads again, after something changed them.
    pub(crate) fn refresh_thread_lists(&mut self, cx: &mut Context<Self>) {
        for server in self.thread_list_servers() {
            self.refresh_thread_list(server, cx);
        }
    }

    /// Lists `server`'s threads again, once the listing under way is done.
    pub(crate) fn refresh_thread_list(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if !self.threads_layout() {
            return;
        }
        let Some(client) = self
            .threads
            .clients
            .get(&server)
            .filter(|_| self.ready(server))
            .cloned()
        else {
            // Listed once the thread connection opens.
            return;
        };
        let list = &mut self.threads.list;
        if list.listing.contains(&server) {
            list.stale.insert(server);
            return;
        }
        if list.delayed.contains(&server) {
            return;
        }
        if let Some(wait) = list
            .started
            .get(&server)
            .and_then(|at| SPACING.checked_sub(at.elapsed()))
            .filter(|wait| !wait.is_zero())
        {
            list.delayed.insert(server);
            cx.spawn(async move |model, cx| {
                cx.background_executor().timer(wait).await;
                let _ = model.update(cx, |model, cx| {
                    model.threads.list.delayed.remove(&server);
                    model.refresh_thread_list(server, cx);
                });
            })
            .detach();
            return;
        }
        list.listing.insert(server);
        list.started.insert(server, Instant::now());
        let task = cx.background_spawn(async move { client.list_threads() });
        cx.spawn(async move |model, cx| {
            let listed = task.await;
            let _ = model.update(cx, |model, cx| {
                let list = &mut model.threads.list;
                list.listing.remove(&server);
                match listed {
                    Ok(threads) => {
                        list.failed.remove(&server);
                        let at: HashMap<u64, u64> = threads
                            .iter()
                            .map(|thread| (thread.session.get(), thread.updated))
                            .collect();
                        list.listed.insert(server, threads);
                        if list
                            .marks
                            .as_mut()
                            .is_some_and(|marks| marks.prune(server, &at))
                        {
                            model.save_settled_later(cx);
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        list.failed.insert(server, Instant::now());
                        crate::diagnostics::event(
                            "thread-list-failed",
                            format_args!("server={server} error={error}"),
                        );
                    }
                }
                if model.threads.list.stale.remove(&server) {
                    model.refresh_thread_list(server, cx);
                }
            });
        })
        .detach();
    }

    /// The title of a thread `server` listed.
    pub(crate) fn listed_title(&self, server: ServerId, thread: SessionId) -> Option<&str> {
        self.threads
            .list
            .listed
            .get(&server)?
            .iter()
            .find(|listing| listing.session == thread)
            .map(|listing| listing.title.as_str())
            .filter(|title| !title.trim().is_empty())
    }

    /// Shows a thread of the same computer as the one in `pane`, which may
    /// be in another project: its listing says which.
    pub(crate) fn show_related_thread(
        &mut self,
        pane: muxy_app_core::PaneId,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.threads.views.get(&pane) else {
            return;
        };
        let server = view.read(cx).server;
        let find = move |threads: &[ThreadListing]| {
            threads
                .iter()
                .find(|listing| listing.session == session)
                .map(|listing| (listing.project, listing.provider))
        };
        if let Some((project, provider)) =
            self.threads.list.listed.get(&server).and_then(|l| find(l))
        {
            self.show_thread(project, session, provider, cx);
            return;
        }
        // Not listed yet, as in the Projects layout.
        let Some(client) = self.threads.clients.get(&server).cloned() else {
            return;
        };
        let task = cx.background_spawn(async move { client.list_threads() });
        cx.spawn(async move |model, cx| {
            let Some((project, provider)) = task.await.ok().and_then(|threads| find(&threads))
            else {
                return;
            };
            let _ = model.update(cx, |model, cx| {
                model.show_thread(project, session, provider, cx);
            });
        })
        .detach();
    }

    /// The threads of the projects the sidebar's filter lists, most recently
    /// active first.
    pub(crate) fn listed_threads(&self) -> Vec<ListedThread<'_>> {
        let projects: HashSet<_> = self
            .sidebar_projects()
            .into_iter()
            .map(|project| (project.server_id, project.id))
            .collect();
        let now = now_ms();
        let marks = self.threads.list.marks.as_ref();
        let mut threads: Vec<ListedThread<'_>> = self
            .threads
            .list
            .listed
            .iter()
            .flat_map(|(server, threads)| {
                threads.iter().map(|listing| ListedThread {
                    server: *server,
                    listing,
                    group: ThreadGroup::place(
                        listing.state,
                        listing.background > 0,
                        listing.updated,
                        marks.and_then(|marks| marks.get(*server, listing.session.get())),
                        now,
                    ),
                })
            })
            .filter(|thread| projects.contains(&(thread.server, thread.listing.project)))
            .collect();
        threads.sort_by(|a, b| {
            b.listing
                .updated
                .cmp(&a.listing.updated)
                .then_with(|| b.listing.session.cmp(&a.listing.session))
        });
        threads
    }

    /// Whether a group's threads are shown: Working's are unless closed,
    /// Settled's once opened; the cards on top always are.
    pub(crate) fn thread_group_open(&self, group: ThreadGroup) -> bool {
        let toggled = self.threads.list.toggled.contains(&group);
        match group {
            ThreadGroup::NeedsYou | ThreadGroup::Recent => true,
            ThreadGroup::Working => !toggled,
            ThreadGroup::Settled => toggled,
        }
    }

    fn settled_path(&self) -> std::path::PathBuf {
        self.path.with_file_name("settled-threads.json")
    }

    /// Settles a thread, or brings it back, until it has new activity.
    pub(crate) fn set_thread_settled(
        &mut self,
        server: ServerId,
        session: SessionId,
        settled: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(updated) = self
            .threads
            .list
            .listed
            .get(&server)
            .and_then(|threads| threads.iter().find(|thread| thread.session == session))
            .map(|thread| thread.updated)
        else {
            return;
        };
        let path = self.settled_path();
        self.threads
            .list
            .marks
            .get_or_insert_with(|| Marks::load(&path))
            .set(server, session.get(), updated, settled);
        self.save_settled_later(cx);
        cx.notify();
    }

    /// Writes the marks once the choices pause.
    fn save_settled_later(&mut self, cx: &mut Context<Self>) {
        self.threads.list.marks_save = Some(cx.spawn(async move |model, cx| {
            cx.background_executor().timer(MARKS_SAVE_DELAY).await;
            let _ = model.update(cx, Self::flush_settled);
        }));
    }

    /// Writes the marks now when a write is waiting.
    pub(super) fn flush_settled(&mut self, cx: &mut Context<Self>) {
        let list = &mut self.threads.list;
        if list.marks_save.take().is_none() {
            return;
        }
        let Some(bytes) = list.marks.as_ref().map(Marks::serialized) else {
            return;
        };
        let path = self.settled_path();
        if let Err(error) = settled_threads::write(&path, &bytes) {
            self.fail(
                tr!("Could not save settled threads: %@", &error.to_string()).to_string(),
                cx,
            );
        }
    }

    pub(crate) fn toggle_thread_group(&mut self, group: ThreadGroup, cx: &mut Context<Self>) {
        let list = &mut self.threads.list;
        if !list.toggled.remove(&group) {
            list.toggled.insert(group);
        }
        list.settled_shown = SETTLED_PAGE;
        cx.notify();
    }

    pub(crate) fn show_more_settled(&mut self, cx: &mut Context<Self>) {
        let list = &mut self.threads.list;
        list.settled_shown = list.settled_shown.max(SETTLED_PAGE) + SETTLED_PAGE;
        cx.notify();
    }

    /// The thread the active pane shows, if it shows one.
    pub(crate) fn active_thread(&self) -> Option<(ServerId, SessionId)> {
        let pane = self.active_pane()?;
        self.state
            .thread_places()
            .into_iter()
            .find(|place| place.pane == pane)
            .and_then(|place| Some((place.server, place.thread.session?)))
    }

    /// The Automations window: opens it over the app.
    pub(crate) fn show_automations(&mut self, cx: &mut Context<Self>) {
        let active = self
            .active_thread()
            .filter(|(server, _)| server.is_local())
            .map(|(_, session)| session.get());
        let view = cx.new(|cx| {
            crate::views::automations::AutomationsView::new(
                self.theme.clone(),
                self.metrics,
                active,
                cx,
            )
        });
        self.focus_later(gpui::Focusable::focus_handle(&view, cx), cx);
        self.overlay_subscription = Some(cx.subscribe(&view, |model, view, event, cx| {
            use crate::views::automations::AutomationsEvent;
            match event {
                AutomationsEvent::Dismiss => model.dismiss_overlay(cx),
                AutomationsEvent::OpenThread(session) => {
                    if !model.open_local_thread(*session, cx) {
                        view.update(cx, crate::views::automations::AutomationsView::not_here);
                    }
                }
            }
        }));
        self.overlay = Some(crate::views::overlays::Overlay::Automations(view));
        cx.notify();
    }

    /// Shows the thread of this computer with session number `session`;
    /// false when the list of threads doesn't have it.
    pub(crate) fn open_local_thread(&mut self, session: u64, cx: &mut Context<Self>) -> bool {
        let Some(listing) = self
            .threads
            .list
            .listed
            .get(&ServerId::local())
            .and_then(|threads| {
                threads
                    .iter()
                    .find(|thread| thread.session.get() == session)
            })
            .map(|thread| (thread.project, thread.session, thread.provider))
        else {
            return false;
        };
        self.dismiss_overlay(cx);
        self.show_thread(listing.0, listing.1, listing.2, cx);
        true
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::settled_threads::Mark;
    use super::*;

    const DAY: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 100 * DAY;

    fn place(state: AgentState, updated: u64, mark: Option<Mark>) -> ThreadGroup {
        ThreadGroup::place(state, false, updated, mark, NOW)
    }

    #[test]
    fn a_thread_with_background_work_is_not_finished() {
        let fresh = NOW - 1000;
        let place = |state, mark| ThreadGroup::place(state, true, fresh, mark, NOW);
        assert_eq!(place(AgentState::Done, None), ThreadGroup::Working);
        assert_eq!(place(AgentState::Idle, None), ThreadGroup::Working);
        assert_eq!(place(AgentState::Blocked, None), ThreadGroup::NeedsYou);
        // A server left running must not keep a thread the user settled.
        let mark = Some(Mark {
            updated: fresh,
            settled: true,
        });
        assert_eq!(place(AgentState::Idle, mark), ThreadGroup::Settled);
    }

    #[test]
    fn the_open_thread_shows_in_a_folded_or_long_section() {
        assert_eq!(section_picks(5, false, 100, None), Vec::<usize>::new());
        assert_eq!(section_picks(5, false, 100, Some(3)), vec![3]);
        assert_eq!(section_picks(5, true, 100, Some(3)), vec![0, 1, 2, 3, 4]);
        assert_eq!(section_picks(5, true, 2, Some(3)), vec![0, 1, 3]);
        assert_eq!(section_picks(5, true, 2, Some(1)), vec![0, 1]);
        assert_eq!(section_picks(5, false, 100, Some(9)), Vec::<usize>::new());
    }

    #[test]
    fn threads_are_grouped_as_t3_code_groups_them() {
        let fresh = NOW - 1000;
        assert_eq!(
            place(AgentState::Blocked, fresh, None),
            ThreadGroup::NeedsYou
        );
        assert_eq!(place(AgentState::Done, fresh, None), ThreadGroup::NeedsYou);
        assert_eq!(
            place(AgentState::Working, fresh, None),
            ThreadGroup::Working
        );
        assert_eq!(place(AgentState::Idle, fresh, None), ThreadGroup::Recent);
        assert_eq!(place(AgentState::Unknown, fresh, None), ThreadGroup::Recent);
    }

    #[test]
    fn idle_threads_settle_by_themselves_after_three_days() {
        assert_eq!(
            place(AgentState::Idle, NOW - 3 * DAY - 1, None),
            ThreadGroup::Settled
        );
        assert_eq!(
            place(AgentState::Idle, NOW - 2 * DAY, None),
            ThreadGroup::Recent
        );
        // Only idle ones: a finished thread nobody looked at stays on top.
        assert_eq!(
            place(AgentState::Done, NOW - 9 * DAY, None),
            ThreadGroup::NeedsYou
        );
    }

    #[test]
    fn a_settled_thread_comes_back_on_new_activity_and_working_is_never_settled() {
        let at = NOW - DAY;
        let mark = Some(Mark {
            updated: at,
            settled: true,
        });
        assert_eq!(place(AgentState::Done, at, mark), ThreadGroup::Settled);
        assert_eq!(place(AgentState::Done, at + 1, mark), ThreadGroup::NeedsYou);
        assert_eq!(place(AgentState::Working, at, mark), ThreadGroup::Working);
    }
}
