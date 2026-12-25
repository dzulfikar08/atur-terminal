//! **Import Scheduled Tasks from T3 Code**: what each task would become, the
//! ones the user picks, and what happened to them. The rules are in
//! `cloud::t3_import`.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};
use muxy_app_core::ProjectId;
use muxy_client::Client;
use muxy_protocol::ScheduledTask;
use muxy_ui::components::IconGlyph;
use muxy_ui::controls::{self, Style};
use muxy_ui::icon::Icon;
use muxy_ui::theme::{Metrics, Theme};
use muxy_ui::tr;
use serde_json::Value;

use crate::cloud::account::{self, Store};
use crate::cloud::api::{Api, ApiError};
use crate::cloud::automation::{self, Features};
use crate::cloud::t3_import::{self, Assessment, Chosen, Ledger, Outcome};

pub(crate) enum TasksEvent {
    Dismiss,
    /// Sign in, in the Automations window.
    Automations,
}

impl EventEmitter<TasksEvent> for TasksView {}

struct Row {
    task: ScheduledTask,
    assessed: Assessment,
    imported: bool,
    /// The automation it already is, which lacks its worktree.
    lacks_worktree: Option<String>,
    /// The bridge of the machine its automation is, or would be, on can't
    /// start threads in new worktrees.
    old_bridge: bool,
}

/// What Atur Cloud says, if it can be asked.
enum Cloud {
    SignedOut,
    Unreachable(String),
    /// The machine that is this computer's server, by id and name.
    Ready(Option<Machine>),
}

struct Machine {
    id: String,
    name: String,
}

struct Loaded {
    rows: Vec<Row>,
    cloud: Cloud,
}

pub(crate) struct TasksView {
    theme: Theme,
    metrics: Metrics,
    client: Client,
    projects: Vec<ProjectId>,
    loaded: Option<Result<Loaded, String>>,
    selected: HashSet<String>,
    results: HashMap<String, Outcome>,
    working: bool,
    error: Option<String>,
    focus: FocusHandle,
}

fn api() -> Result<Option<Api>, String> {
    let base = account::base_url()?;
    Ok(Store::default_location()
        .ok()
        .and_then(|store| store.load())
        .map(|account| Api::new(base, &account)))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

/// Reads T3 Code through the server, then what Atur Cloud already has.
fn load(client: &Client, projects: &[ProjectId]) -> Result<Loaded, String> {
    let tasks = client
        .scheduled_tasks()
        .map_err(|error| error.to_string())?;
    let now = now_ms();
    let mut rows: Vec<Row> = tasks
        .into_iter()
        .map(|task| Row {
            assessed: t3_import::assess(&task, now),
            task,
            imported: false,
            lacks_worktree: None,
            old_bridge: false,
        })
        .collect();
    let cloud = match api() {
        Err(error) => Cloud::Unreachable(error),
        Ok(None) => Cloud::SignedOut,
        Ok(Some(api)) => match api
            .automations()
            .and_then(|listed| Ok((listed, api.threads()?)))
        {
            Ok((listed, threads)) => compare(&api, &mut rows, &listed, &threads, projects),
            Err(ApiError::SignedOut) => Cloud::SignedOut,
            Err(ApiError::Failed(message)) => Cloud::Unreachable(message),
        },
    };
    Ok(Loaded { rows, cloud })
}

/// Marks each row with what the cloud already has of it, and what it can't
/// take yet.
fn compare(
    api: &Api,
    rows: &mut [Row],
    listed: &Value,
    threads: &Value,
    projects: &[ProjectId],
) -> Cloud {
    let features = Features::from_list(listed);
    let made = Ledger::default_location()
        .and_then(|ledger| ledger.load())
        .unwrap_or_default();
    // Without the bridges' versions, nothing is claimed of them.
    let old: Vec<String> = api
        .machines()
        .map_or_default(|reply| automation::Machine::list_from_json(&reply))
        .into_iter()
        .filter(|machine| machine.no_worktrees)
        .map(|machine| machine.id)
        .collect();
    let here = t3_import::machine_of(threads, projects);
    for row in rows {
        let body = row.assessed.body.as_ref();
        let found = t3_import::existing(listed, &made, &row.task.source, body);
        row.imported = found.is_some();
        // The automation's own machine, when there is one.
        let machine = found.as_deref().and_then(|id| {
            listed["automations"]
                .as_array()?
                .iter()
                .find(|automation| automation["id"] == id)?["machine"]
                .as_str()
        });
        let machine = machine.or(here.as_ref().map(|(id, _)| id.as_str()));
        row.old_bridge = machine.is_some_and(|machine| old.iter().any(|old| old == machine));
        if let Some(body) = body {
            row.lacks_worktree =
                found.filter(|id| features.worktree && t3_import::lacks_worktree(listed, id, body));
            if !row.imported && !features.take(body) {
                row.assessed.blocked.push(t3_import::not_yet());
                row.assessed.body = None;
            }
        }
    }
    Cloud::Ready(here.map(|(id, name)| Machine { id, name }))
}

/// What became of a row, and whether that is bad news.
fn state_text(outcome: Option<&Outcome>, imported: bool) -> Option<(String, bool)> {
    let (text, bad) = match outcome {
        Some(Outcome::Created) => (tr!("Imported, paused"), false),
        Some(Outcome::Unpaused { automation, error }) => (
            tr!(
                "Created but couldn't be paused (automation %@): %@. Turn it off in Automations.",
                automation,
                error
            ),
            true,
        ),
        Some(Outcome::NotKept {
            automation,
            dropped,
            error: None,
        }) => (
            tr!(
                "Created, but Atur Cloud didn't keep %@ (automation %@). It is paused; don't turn it on.",
                dropped,
                automation
            ),
            true,
        ),
        Some(Outcome::NotKept {
            automation,
            dropped,
            error: Some(error),
        }) => (
            tr!(
                "Created, but Atur Cloud didn't keep %@ (automation %@), and pausing it failed: %@. Turn it off in Automations.",
                dropped,
                automation,
                error
            ),
            true,
        ),
        Some(Outcome::Failed(message)) => (tr!("Not imported: %@", message), true),
        Some(Outcome::Existed) => (tr!("Already an automation"), false),
        None if imported => (tr!("Already an automation"), false),
        None => return None,
    };
    Some((text.to_string(), bad))
}

impl TasksView {
    pub(crate) fn new(
        theme: Theme,
        metrics: Metrics,
        client: Client,
        projects: Vec<ProjectId>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            theme,
            metrics,
            client,
            projects,
            loaded: None,
            selected: HashSet::new(),
            results: HashMap::new(),
            working: false,
            error: None,
            focus: cx.focus_handle(),
        };
        view.reload(cx);
        view
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loaded = None;
        let (client, projects) = (self.client.clone(), self.projects.clone());
        let task = cx.background_spawn(async move { load(&client, &projects) });
        cx.spawn(async move |this, cx| {
            let loaded = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loaded = Some(loaded);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The rows that can be picked: importable and not yet an automation.
    fn open_rows(&self) -> impl Iterator<Item = &Row> {
        self.loaded
            .iter()
            .filter_map(|loaded| loaded.as_ref().ok())
            .flat_map(|loaded| &loaded.rows)
            .filter(|row| {
                !row.imported
                    && row.assessed.body.is_some()
                    && !self.results.contains_key(&row.task.source)
            })
    }

    fn machine(&self) -> Option<&Machine> {
        match &self.loaded.as_ref()?.as_ref().ok()?.cloud {
            Cloud::Ready(machine) => machine.as_ref(),
            _ => None,
        }
    }

    fn toggle(&mut self, source: &str, cx: &mut Context<Self>) {
        if !self.selected.remove(source) {
            self.selected.insert(source.to_owned());
        }
        cx.notify();
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        // Ones ticked by hand stay ticked.
        let all: Vec<String> = self
            .open_rows()
            .filter(|row| t3_import::picked_by_select_all(&row.assessed))
            .map(|row| row.task.source.clone())
            .collect();
        self.selected.extend(all);
        cx.notify();
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        let Some(machine) = self.machine().map(|machine| machine.id.clone()) else {
            return;
        };
        let tasks: Vec<_> = self
            .open_rows()
            .filter(|row| self.selected.contains(&row.task.source))
            .filter_map(|row| {
                Some(Chosen {
                    source: row.task.source.clone(),
                    body: row.assessed.body.clone()?,
                    wants_worktree: row.assessed.wants_worktree,
                    differs: row.assessed.differs.clone(),
                })
            })
            .collect();
        if tasks.is_empty() {
            return;
        }
        self.working = true;
        self.error = None;
        let task = cx.background_spawn(async move {
            let api = api()
                .map_err(ApiError::Failed)?
                .ok_or(ApiError::SignedOut)?;
            let ledger =
                Ledger::default_location().map_err(|error| ApiError::Failed(error.to_string()))?;
            t3_import::import(&api, &ledger, &machine, &tasks)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.working = false;
                match result {
                    Ok(outcomes) => {
                        for (source, outcome) in outcomes {
                            view.selected.remove(&source);
                            view.results.insert(source, outcome);
                        }
                    }
                    Err(ApiError::SignedOut) => {
                        view.error = Some(
                            tr!("Signed out of Atur, sign in again in Automations").to_string(),
                        );
                    }
                    Err(ApiError::Failed(message)) => view.error = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn add_worktree(&mut self, source: &str, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        let Some((task, automation)) = self.row_of(source).and_then(|row| {
            let chosen = Chosen {
                source: row.task.source.clone(),
                body: row.assessed.body.clone()?,
                wants_worktree: row.assessed.wants_worktree,
                differs: row.assessed.differs.clone(),
            };
            Some((chosen, row.lacks_worktree.clone()?))
        }) else {
            return;
        };
        self.working = true;
        self.error = None;
        let work = cx.background_spawn(async move {
            let api = api()
                .map_err(ApiError::Failed)?
                .ok_or(ApiError::SignedOut)?;
            let ledger =
                Ledger::default_location().map_err(|error| ApiError::Failed(error.to_string()))?;
            t3_import::add_worktree(&api, &ledger, &task, &automation)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |view, cx| {
                view.working = false;
                match result {
                    Ok(note) => {
                        view.error = note;
                        view.reload(cx);
                    }
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn row_of(&self, source: &str) -> Option<&Row> {
        self.loaded
            .as_ref()?
            .as_ref()
            .ok()?
            .rows
            .iter()
            .find(|row| row.task.source == source)
    }

    fn muted(&self, text: impl Into<SharedString>) -> gpui::Div {
        div()
            .text_size(self.metrics.font_footnote())
            .text_color(self.theme.fg_muted)
            .child(text.into())
    }

    fn style(&self) -> Style<'_> {
        Style {
            theme: &self.theme,
            metrics: &self.metrics,
        }
    }

    /// What an imported row still misses, and a bridge too old for it.
    fn worktree_notes(&self, row: &Row, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        let source = row.task.source.clone();
        if row.lacks_worktree.is_some() {
            notes.push(
                self.muted(t3_import::without_worktree())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(self.theme.warning)
                    .into_any_element(),
            );
            notes.push(
                div()
                    .flex()
                    .child(controls::button(
                        self.style(),
                        &format!("t3-task-worktree-{source}"),
                        &tr!("Add New Worktree Each Run"),
                        !self.working,
                        cx.listener(move |view, _, _, cx| view.add_worktree(&source, cx)),
                    ))
                    .into_any_element(),
            );
        }
        let wants_worktree = row
            .assessed
            .body
            .as_ref()
            .is_some_and(|body| body["worktree"].is_object());
        if wants_worktree && row.old_bridge {
            notes.push(
                self.muted(tr!("Its runs will fail until atur-bridge on the machine is updated to 0.5.0 or later."))
                    .text_color(self.theme.warning)
                    .into_any_element(),
            );
        }
        notes
    }

    #[allow(clippy::too_many_lines, reason = "The row, top to bottom")]
    fn row(&self, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let metrics = &self.metrics;
        let source = row.task.source.clone();
        let outcome = self.results.get(&source);
        let pickable = !row.imported && row.assessed.body.is_some() && outcome.is_none();
        let selected = self.selected.contains(&source);
        let mut facts = vec![row.assessed.schedule.clone()];
        if !row.task.project.is_empty() {
            facts.insert(0, row.task.project.clone());
        }
        if !row.task.enabled {
            facts.push(tr!("off in T3 Code").to_string());
        } else if let Some(next) = row.task.next_run.and_then(|at| i64::try_from(at).ok()) {
            facts.push(tr!("Next %@", &super::automations::when(next)).to_string());
        }
        let state = state_text(outcome, row.imported);
        let mut body = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(metrics.spacing2())
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(SharedString::from(row.task.title.clone())),
            )
            .child(self.muted(facts.join(" · ")));
        // The heading once, then each reason.
        if !row.assessed.blocked.is_empty() {
            body = body.child(
                self.muted(tr!("Can't import, because:"))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(self.theme.danger),
            );
            for reason in &row.assessed.blocked {
                body = body.child(
                    self.muted(format!("• {reason}"))
                        .pl(metrics.spacing4())
                        .text_color(self.theme.danger),
                );
            }
        }
        if let Some(warning) = &row.assessed.warning {
            // A triangle marks it, so it doesn't rest on its colour.
            body = body.child(
                div()
                    .flex()
                    .items_start()
                    .gap(metrics.spacing3())
                    .text_size(metrics.font_footnote())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(self.theme.warning)
                    .child(
                        div()
                            .flex_none()
                            .pt(metrics.scaled(1.0))
                            .child(IconGlyph::new(
                                Icon::TriangleAlert,
                                metrics.icon_xs(),
                                self.theme.warning,
                            )),
                    )
                    .child(
                        div()
                            .min_w(px(0.0))
                            .child(SharedString::from(warning.clone())),
                    ),
            );
        }
        body = body.children(self.worktree_notes(row, cx));
        for difference in &row.assessed.differs {
            body = body.child(self.muted(tr!("Differs: %@", difference)));
        }
        if let Some((text, error)) = state {
            body = body.child(
                self.muted(text)
                    .when(error, |line| line.text_color(self.theme.danger)),
            );
        }
        div()
            .id(SharedString::from(format!("t3-task-{source}")))
            .flex()
            .gap(metrics.spacing5())
            .px(metrics.spacing5())
            .py(metrics.spacing4())
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(if selected {
                self.theme.accent
            } else {
                self.theme.border
            })
            .when(pickable, |element| {
                let source = source.clone();
                element.child(controls::toggle(
                    self.style(),
                    &format!("t3-task-{source}"),
                    selected,
                    cx.listener(move |view, _, _, cx| view.toggle(&source, cx)),
                ))
            })
            // Titles line up whether or not a row can be picked.
            .when(!pickable, |element| {
                element.child(div().flex_none().w(metrics.scaled(28.0)))
            })
            .child(body)
            .into_any_element()
    }

    fn buttons(&self, cx: &mut Context<Self>) -> gpui::Div {
        let ready = self.machine().is_some() && !self.working;
        let count = self.selected.len();
        div()
            .flex()
            .flex_wrap()
            .gap(self.metrics.spacing4())
            .child(controls::button(
                self.style(),
                "t3-tasks-import",
                &if self.working {
                    tr!("Importing…")
                } else {
                    tr!("Import %@ selected", count.to_string())
                },
                ready && count > 0,
                cx.listener(|view, _, _, cx| view.import(cx)),
            ))
            .child(controls::button(
                self.style(),
                "t3-tasks-all",
                &tr!("Select all"),
                !self.working,
                cx.listener(|view, _, _, cx| view.select_all(cx)),
            ))
            .child(controls::button(
                self.style(),
                "t3-tasks-refresh",
                &tr!("Refresh"),
                !self.working,
                cx.listener(|view, _, _, cx| view.reload(cx)),
            ))
            .child(controls::button(
                self.style(),
                "t3-tasks-automations",
                &tr!("Automations…"),
                !self.working,
                cx.listener(|_, _, _, cx| cx.emit(TasksEvent::Automations)),
            ))
    }

    fn body(&self, cx: &mut Context<Self>) -> AnyElement {
        let loaded = match &self.loaded {
            None => return self.muted(tr!("Reading T3 Code…")).into_any_element(),
            Some(Err(error)) => {
                return self
                    .muted(tr!("Couldn't read T3 Code: %@", error))
                    .into_any_element();
            }
            Some(Ok(loaded)) => loaded,
        };
        if loaded.rows.is_empty() {
            return self
                .muted(tr!("T3 Code has no scheduled tasks on this server."))
                .into_any_element();
        }
        let problem = match &loaded.cloud {
            Cloud::SignedOut => Some(tr!("Sign in to Atur to import these.").to_string()),
            Cloud::Unreachable(message) => {
                Some(tr!("Couldn't reach Atur Cloud: %@", message.as_str()).to_string())
            }
            Cloud::Ready(None) => Some(
                tr!("No connected machine is this computer. Connect it to Atur and keep it online, then refresh.")
                    .to_string(),
            ),
            Cloud::Ready(Some(machine)) => {
                Some(tr!("They will run on %@.", &machine.name).to_string())
            }
        };
        let unpaused = self.results.values().any(|outcome| {
            matches!(
                outcome,
                Outcome::Unpaused { .. } | Outcome::NotKept { error: Some(_), .. }
            )
        });
        let by_hand = self.open_rows().any(|row| row.assessed.warning.is_some());
        let rows: Vec<AnyElement> = loaded.rows.iter().map(|row| self.row(row, cx)).collect();
        div()
            .flex()
            .flex_col()
            .gap(self.metrics.spacing4())
            .child(self.muted(tr!(
                "Imported automations start paused. Turn a task off in T3 Code before you turn its automation on, or it runs in both. Atur runs them only while the machine is online; a run that was missed isn't made up."
            )))
            .when(unpaused, |column| {
                column.child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(self.theme.danger)
                        .child(tr!("An automation was created but couldn't be paused, so it may run. Turn it off in Automations.")),
                )
            })
            .children(problem.map(|text| self.muted(text)))
            .when(by_hand, |column| {
                column.child(
                    self.muted(tr!("“Select all” skips the tasks marked with a warning triangle; tick each of those yourself."))
                        .text_color(self.theme.warning),
                )
            })
            .children(
                self.error
                    .clone()
                    .map(|error| self.muted(error).text_color(self.theme.danger)),
            )
            .child(self.buttons(cx))
            .children(rows)
            .into_any_element()
    }
}

impl Focusable for TasksView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TasksView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = &self.metrics;
        let width = metrics
            .scaled(680.0)
            .min((window.viewport_size().width - px(16.0)).max(px(0.0)));
        let height = (window.viewport_size().height - metrics.scaled(80.0)).max(px(0.0));
        let header = div()
            .flex()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(metrics.font_headline())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr!("Scheduled Tasks from T3 Code")),
            )
            .child(controls::button(
                self.style(),
                "t3-tasks-close",
                &tr!("Close"),
                true,
                cx.listener(|_, _, _, cx| cx.emit(TasksEvent::Dismiss)),
            ));
        let body = self.body(cx);
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                muxy_ui::popover::surface(&self.theme, *metrics)
                    .shadow(muxy_ui::theme::Elevation::Modal.shadow(self.theme.bg))
                    .id("t3-tasks")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            cx.emit(TasksEvent::Dismiss);
                            cx.stop_propagation();
                        }
                    }))
                    .w(width)
                    .max_h(height)
                    .overflow_y_scroll()
                    .p(metrics.spacing8())
                    .gap(metrics.scaled(14.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(header)
                    .child(body),
            )
    }
}
