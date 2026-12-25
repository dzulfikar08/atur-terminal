//! What the Automations window draws.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled, Window, div, px,
};
use muxy_ui::components::{ButtonInteraction as _, IconGlyph};
use muxy_ui::controls::{self, Style};
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::{AutomationsView, Screen, form};
use crate::cloud::automation::{Automation, Run, Trigger};
use crate::model::thread_imports::ago;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

/// "5m ago" for a past time, "in 3h" for a coming one.
pub(in crate::views) fn when(at: i64) -> String {
    let difference = at - now_ms();
    let span = ago(difference.unsigned_abs());
    if difference > 0 {
        tr!("in %@", &span).to_string()
    } else if span == tr!("now") {
        span
    } else {
        tr!("%@ ago", &span).to_string()
    }
}

pub(super) fn day_label(day: usize) -> SharedString {
    match day {
        0 => tr!("Sun"),
        1 => tr!("Mon"),
        2 => tr!("Tue"),
        3 => tr!("Wed"),
        4 => tr!("Thu"),
        5 => tr!("Fri"),
        _ => tr!("Sat"),
    }
}

pub(super) fn status_text(status: &str) -> String {
    match status {
        "running" => tr!("is running"),
        "started" => tr!("started"),
        "missed" => tr!("was missed"),
        "failed" => tr!("failed"),
        "filtered" => tr!("was filtered out"),
        "throttled" => tr!("was held back"),
        other => return other.to_owned(),
    }
    .to_string()
}

fn source_text(source: &str) -> String {
    match source {
        "schedule" => tr!("Schedule"),
        "webhook" => tr!("Webhook"),
        "issue" => tr!("Issue"),
        "manual" => tr!("Started by hand"),
        other => return other.to_owned(),
    }
    .to_string()
}

fn access_text(access: &str) -> SharedString {
    match access {
        "edits" => tr!("Edit files"),
        "full" => tr!("Full access"),
        _ => tr!("Ask first"),
    }
}

fn agent_text(agent: &str) -> String {
    crate::cloud::automation::AGENTS
        .iter()
        .find(|(key, _)| *key == agent)
        .map_or_else(|| agent.to_owned(), |(_, label)| (*label).to_owned())
}

/// A filled button for the main action.
pub(super) fn primary(
    view: &AutomationsView,
    id: &'static str,
    label: SharedString,
    enabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (theme, metrics) = (&view.theme, &view.metrics);
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(metrics.control_medium())
        .px(metrics.spacing5())
        .rounded(metrics.radius_sm())
        .bg(theme.accent)
        .text_color(theme.accent_foreground)
        .text_size(metrics.font_footnote())
        .font_weight(FontWeight::MEDIUM)
        .when(!enabled, |button| button.opacity(0.4))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|style| style.opacity(0.85))
                .button_interaction(on_click)
        })
        .child(label)
        .into_any_element()
}

/// "Open on the web", for what the window doesn't edit.
pub(super) fn web_button(view: &AutomationsView, cx: &mut Context<AutomationsView>) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    controls::button(
        style,
        "automation-web",
        &tr!("Open on the web"),
        view.base.is_ok(),
        cx.listener(|view, _, _, cx| view.open_web(cx)),
    )
    .into_any_element()
}

fn muted(view: &AutomationsView, text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(view.metrics.font_footnote())
        .text_color(view.theme.fg_muted)
        .child(text.into())
}

impl Render for AutomationsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let width = metrics
            .scaled(680.0)
            .min((window.viewport_size().width - px(16.0)).max(px(0.0)));
        let height = (window.viewport_size().height - metrics.scaled(80.0)).max(px(0.0));
        let body = match &self.screen {
            Screen::SignedOut => self.signed_out(cx),
            Screen::List => self.list(cx),
            Screen::Detail(id) => self.detail(&id.clone(), cx),
            Screen::Form => form::render(self, cx),
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                muxy_ui::popover::surface(theme, *metrics)
                    .shadow(muxy_ui::theme::Elevation::Modal.shadow(theme.bg))
                    .id("automations")
                    .debug_selector(|| "automations".into())
                    .track_focus(&self.focus)
                    .key_context("Automations")
                    .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            view.back(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .w(width)
                    .max_h(height)
                    .overflow_y_scroll()
                    .p(metrics.spacing8())
                    .gap(metrics.scaled(14.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.header(cx))
                    .when_some(self.notice.clone(), |surface, notice| {
                        surface.child(
                            div()
                                .debug_selector(|| "automations-notice".into())
                                .text_size(metrics.font_footnote())
                                .text_color(if notice.error {
                                    theme.danger
                                } else {
                                    theme.fg_muted
                                })
                                .child(SharedString::from(notice.text)),
                        )
                    })
                    .when_some(self.secret.clone(), |surface, secret| {
                        surface.child(self.secret_card(&secret, cx))
                    })
                    .child(body),
            )
    }
}

impl AutomationsView {
    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let metrics = &self.metrics;
        div()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(metrics.font_headline())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr!("Automations")),
            )
            .when_some(self.account.as_ref(), |row, account| {
                row.child(muted(self, SharedString::from(account.email.clone())))
                    .child(controls::button(
                        style,
                        "automations-sign-out",
                        &tr!("Sign out"),
                        true,
                        cx.listener(|view, _, _, cx| view.sign_out(cx)),
                    ))
            })
            .child(controls::button(
                style,
                "automations-close",
                &tr!("Close"),
                true,
                cx.listener(|view, _, _, cx| view.dismiss(cx)),
            ))
            .into_any_element()
    }

    fn signed_out(&self, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let waiting = self.signing_in.is_some();
        div()
            .flex()
            .flex_col()
            .gap(self.metrics.spacing5())
            .child(muted(
                self,
                tr!("Sign in to Atur to list, run and edit the automations that start agent threads on your machines."),
            ))
            .child(
                div()
                    .flex()
                    .gap(self.metrics.spacing4())
                    .child(primary(
                        self,
                        "automations-sign-in",
                        if waiting {
                            tr!("Waiting for the browser…")
                        } else {
                            tr!("Sign in")
                        },
                        !waiting && self.base.is_ok(),
                        cx.listener(|view, _, _, cx| view.sign_in(cx)),
                    ))
                    .when(waiting, |row| {
                        row.child(controls::button(
                            style,
                            "automations-sign-in-cancel",
                            &tr!("Cancel"),
                            true,
                            cx.listener(|view, _, _, cx| view.cancel_sign_in(cx)),
                        ))
                    }),
            )
            .when(waiting, |column| {
                column.child(muted(
                    self,
                    tr!(
                        "Approve the sign-in in the browser window that opened. Allow only if it shows the code %@.",
                        &self.sign_in_code
                    ),
                ))
            })
            .into_any_element()
    }

    fn list(&self, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let rows: Vec<AnyElement> = self
            .automations
            .iter()
            .map(|automation| self.row(automation, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(self.metrics.spacing4())
            .child(
                div()
                    .flex()
                    .gap(self.metrics.spacing4())
                    .child(primary(
                        self,
                        "automations-new",
                        tr!("New automation"),
                        self.working == 0,
                        cx.listener(|view, _, _, cx| view.open_form(None, cx)),
                    ))
                    .child(controls::button(
                        style,
                        "automations-refresh",
                        &tr!("Refresh"),
                        true,
                        cx.listener(|view, _, _, cx| view.reload(cx)),
                    ))
                    .child(web_button(self, cx)),
            )
            .when(!self.loaded, |column| {
                column.child(muted(self, tr!("Loading…")))
            })
            // Not while the list couldn't be read: that isn't "none".
            .when(
                self.loaded
                    && rows.is_empty()
                    && !self.notice.as_ref().is_some_and(|notice| notice.error),
                |column| column.child(muted(self, tr!("No automations yet."))),
            )
            .children(rows)
            .into_any_element()
    }

    #[allow(clippy::too_many_lines, reason = "The row, top to bottom")]
    fn row(&self, automation: &Automation, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        let id = automation.id.clone();
        let toggle_id = automation.id.clone();
        let mut facts = vec![
            automation.trigger_summary(),
            self.machine_name(&automation.machine),
        ];
        // A failed or missed last run gets a line of its own, flagged and
        // never cut; any other is one more fact.
        let last = automation.last_run.as_ref().map(|run| {
            (
                tr!(
                    "Last: %@ %@",
                    &status_text(&run.status),
                    &when(run.created_at)
                )
                .to_string(),
                matches!(run.status.as_str(), "failed" | "missed"),
            )
        });
        let flagged = last
            .as_ref()
            .filter(|(_, bad)| *bad)
            .map(|(text, _)| text.clone());
        if let Some((text, false)) = &last {
            facts.push(text.clone());
        }
        if let (true, Some(next)) = (automation.enabled, automation.next_run_at) {
            facts.push(tr!("Next %@", &when(next)).to_string());
        }
        div()
            .id(SharedString::from(format!("automation-row-{id}")))
            .debug_selector({
                let selector = format!("automation-row-{id}");
                move || selector.clone()
            })
            .flex()
            .items_center()
            .gap(metrics.spacing5())
            .px(metrics.spacing5())
            .py(metrics.spacing4())
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .hover(|hover| hover.bg(theme.hover))
            .on_click(cx.listener(move |view, _, _, cx| view.open_detail(&id, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing2())
                    .child(
                        div()
                            .truncate()
                            .text_size(metrics.font_emphasis())
                            .font_weight(FontWeight::MEDIUM)
                            .child(SharedString::from(automation.name.clone())),
                    )
                    .child(muted(self, SharedString::from(facts.join(" · "))).truncate())
                    .children(flagged.map(|text| {
                        div()
                            .flex()
                            .items_start()
                            .gap(metrics.spacing2())
                            .text_size(metrics.font_footnote())
                            .text_color(theme.danger)
                            .child(
                                div()
                                    .flex_none()
                                    .pt(metrics.scaled(1.0))
                                    .child(IconGlyph::new(
                                        Icon::CircleX,
                                        metrics.icon_xs(),
                                        theme.danger,
                                    )),
                            )
                            .child(div().min_w(px(0.0)).child(SharedString::from(text)))
                    }))
                    .children(
                        self.from_t3
                            .get(&automation.id)
                            .and_then(|entry| entry.warning_for(automation))
                            .map(|warning| muted(self, warning).text_color(theme.warning)),
                    ),
            )
            .child(controls::toggle(
                style,
                &format!("automation-{}", automation.id),
                automation.enabled,
                cx.listener({
                    let enabled = automation.enabled;
                    move |view, _, _, cx| {
                        cx.stop_propagation();
                        view.set_enabled(&toggle_id, !enabled, cx);
                    }
                }),
            ))
            .into_any_element()
    }

    fn detail(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let Some(automation) = self
            .automations
            .iter()
            .find(|automation| automation.id == id)
        else {
            return div()
                .flex()
                .flex_col()
                .gap(self.metrics.spacing4())
                .child(muted(
                    self,
                    if self.loaded {
                        tr!("This automation no longer exists.")
                    } else {
                        tr!("Loading…")
                    },
                ))
                .child(self.back_button(cx))
                .into_any_element();
        };
        let metrics = &self.metrics;
        div()
            .flex()
            .flex_col()
            .gap(metrics.spacing5())
            .child(self.back_button(cx))
            .child(
                div()
                    .text_size(metrics.font_headline())
                    .font_weight(FontWeight::MEDIUM)
                    .child(SharedString::from(automation.name.clone())),
            )
            .children(self.bridge_warning(automation))
            .children(self.t3_notes(automation))
            .child(self.detail_actions(automation, cx))
            .child(self.facts(automation, cx))
            .child(self.runs_list(automation, cx))
            .into_any_element()
    }

    /// What an imported automation does differently from its task, right by
    /// its on/off button.
    fn t3_notes(&self, automation: &Automation) -> Option<gpui::Div> {
        let entry = self.from_t3.get(&automation.id)?;
        let mut notes = div().flex().flex_col().gap(self.metrics.spacing2());
        if !automation.enabled {
            notes = notes.child(muted(
                self,
                tr!("Imported from T3 Code. Turn the task off there before turning this on, or it runs in both."),
            ));
        }
        if let Some(warning) = entry.warning_for(automation) {
            notes = notes.child(
                muted(self, SharedString::from(warning))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(self.theme.warning),
            );
        }
        for difference in &entry.differs {
            notes = notes.child(muted(self, tr!("Differs: %@", difference)));
        }
        Some(notes)
    }

    /// Its runs need a newer bridge than the machine has.
    fn bridge_warning(&self, automation: &Automation) -> Option<gpui::Div> {
        let machine = self
            .machines
            .iter()
            .find(|machine| machine.id == automation.machine)?;
        (automation.worktree.is_object() && machine.no_worktrees).then(|| {
            muted(
                self,
                tr!(
                    "Runs will fail until atur-bridge on %@ is 0.5.0 or later with the Atur Terminal backend.",
                    &machine.name
                ),
            )
            .text_color(self.theme.warning)
        })
    }

    fn back_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        div()
            .flex()
            .child(controls::button(
                style,
                "automations-back",
                &tr!("Back"),
                true,
                cx.listener(|view, _, _, cx| view.back(cx)),
            ))
            .into_any_element()
    }

    fn detail_actions(&self, automation: &Automation, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let idle = self.working == 0;
        let confirming = self.confirm_delete.as_deref() == Some(automation.id.as_str());
        let (run_id, edit_id, delete_id, enable_id) = (
            automation.id.clone(),
            automation.id.clone(),
            automation.id.clone(),
            automation.id.clone(),
        );
        let enabled = automation.enabled;
        let mut row = div().flex().flex_wrap().gap(self.metrics.spacing4());
        if confirming {
            row = row
                .child(muted(self, tr!("Delete this automation and its runs?")))
                .child(controls::button(
                    style,
                    "automation-delete-confirm",
                    &tr!("Delete"),
                    idle,
                    cx.listener(move |view, _, _, cx| view.delete(&delete_id, cx)),
                ))
                .child(controls::button(
                    style,
                    "automation-delete-cancel",
                    &tr!("Keep"),
                    true,
                    cx.listener(|view, _, _, cx| view.cancel_delete(cx)),
                ));
            return row.into_any_element();
        }
        if self.confirm_run.as_deref() == Some(automation.id.as_str()) {
            let anyway = automation.id.clone();
            return row
                .child(muted(
                    self,
                    tr!("The last run may have started a thread. Check the machine's threads before running it again."),
                )
                .text_color(self.theme.warning))
                .child(controls::button(
                    style,
                    "automation-run-anyway",
                    &tr!("Run anyway"),
                    idle,
                    cx.listener(move |view, _, _, cx| view.run_now(&anyway, cx)),
                ))
                .child(controls::button(
                    style,
                    "automation-run-cancel",
                    &tr!("Cancel"),
                    true,
                    cx.listener(|view, _, _, cx| {
                        view.confirm_run = None;
                        cx.notify();
                    }),
                ))
                .into_any_element();
        }
        row = row
            .child(controls::button(
                style,
                "automation-toggle",
                &if enabled {
                    tr!("Turn off")
                } else {
                    tr!("Turn on")
                },
                idle,
                cx.listener(move |view, _, _, cx| view.set_enabled(&enable_id, !enabled, cx)),
            ))
            .when(automation.trigger != Trigger::Issue, |row| {
                row.child(controls::button(
                    style,
                    "automation-run",
                    &tr!("Run now"),
                    idle,
                    cx.listener(move |view, _, _, cx| view.run_now(&run_id, cx)),
                ))
            })
            .child(controls::button(
                style,
                "automation-edit",
                &tr!("Edit"),
                idle,
                cx.listener(move |view, _, _, cx| view.open_form(Some(&edit_id), cx)),
            ))
            .child(controls::button(
                style,
                "automation-delete",
                &tr!("Delete"),
                idle,
                cx.listener({
                    let id = automation.id.clone();
                    move |view, _, _, cx| view.ask_delete(&id, cx)
                }),
            ))
            .child(web_button(self, cx));
        row.into_any_element()
    }

    fn facts(&self, automation: &Automation, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let metrics = &self.metrics;
        let fact = |label: SharedString, value: String| {
            div()
                .flex()
                .gap(metrics.spacing5())
                .child(
                    div()
                        .w(metrics.scaled(120.0))
                        .flex_none()
                        .child(muted(self, label)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(metrics.font_footnote())
                        .child(SharedString::from(value)),
                )
        };
        let destination = match (&automation.thread, automation.continues) {
            (Some(thread), true) => tr!("Thread %@", thread).to_string(),
            _ => tr!("A new thread").to_string(),
        };
        let agent = match &automation.model {
            Some(model) => format!("{} · {model}", agent_text(&automation.agent)),
            None => agent_text(&automation.agent),
        };
        div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .child(fact(tr!("When"), automation.trigger_summary()))
            .child(fact(tr!("Machine"), self.machine_name(&automation.machine)))
            .child(fact(tr!("Goes to"), destination))
            .when(automation.worktree.is_object(), |column| {
                let base = automation.worktree["base_ref"]
                    .as_str()
                    .map_or_else(|| tr!("the default branch").to_string(), str::to_owned);
                let text = if automation.worktree["from_origin"] == true {
                    tr!("New each run, from %@ fetched from origin", &base)
                } else {
                    tr!("New each run, from %@", &base)
                };
                column.child(fact(tr!("Worktree"), text.to_string()))
            })
            .child(fact(tr!("Agent"), agent))
            .child(fact(
                tr!("Access"),
                access_text(&automation.access).to_string(),
            ))
            .when(!automation.prompt.is_empty(), |column| {
                column.child(fact(tr!("Prompt"), excerpt(&automation.prompt)))
            })
            .when_some(automation.webhook_url.clone(), |column, url| {
                column.child(fact(tr!("Webhook URL"), url.clone())).child(
                    div()
                        .flex()
                        .gap(metrics.spacing4())
                        .child(controls::button(
                            style,
                            "automation-copy-url",
                            &tr!("Copy URL"),
                            true,
                            cx.listener({
                                let url = url.clone();
                                move |view, _, _, cx| view.copy(&url, &tr!("the URL"), cx)
                            }),
                        ))
                        .child(controls::button(
                            style,
                            "automation-rotate",
                            &tr!("New secret"),
                            self.working == 0,
                            cx.listener({
                                let id = automation.id.clone();
                                move |view, _, _, cx| view.rotate_secret(&id, cx)
                            }),
                        )),
                )
            })
            .into_any_element()
    }

    fn runs_list(&self, automation: &Automation, cx: &mut Context<Self>) -> AnyElement {
        let metrics = &self.metrics;
        let runs = self.runs.get(&automation.id);
        div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .child(
                div()
                    .text_size(metrics.font_emphasis())
                    .font_weight(FontWeight::MEDIUM)
                    .child(tr!("Recent runs")),
            )
            .child(match runs {
                None => muted(self, tr!("Loading…")).into_any_element(),
                Some(runs) if runs.is_empty() => {
                    muted(self, tr!("No runs yet.")).into_any_element()
                }
                Some(runs) => div()
                    .flex()
                    .flex_col()
                    .gap(metrics.spacing3())
                    .children(
                        runs.iter()
                            .enumerate()
                            .map(|(index, run)| self.run_row(index, run, cx)),
                    )
                    .into_any_element(),
            })
            .into_any_element()
    }

    fn run_row(&self, index: usize, run: &Run, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        let bad = matches!(run.status.as_str(), "failed" | "missed");
        let session = run.session();
        let mut line = format!(
            "{} · {} · {}",
            status_text(&run.status),
            source_text(&run.source),
            when(run.created_at)
        );
        if let Some(detail) = &run.detail {
            line.push_str(" · ");
            // Whole: the end may say not to run it again.
            line.push_str(detail);
        }
        div()
            .flex()
            .items_center()
            .gap(metrics.spacing4())
            .when(bad, |row| {
                row.child(IconGlyph::new(
                    if run.status == "failed" {
                        Icon::CircleX
                    } else {
                        Icon::TriangleAlert
                    },
                    metrics.icon_xs(),
                    theme.danger,
                ))
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(metrics.font_footnote())
                    .text_color(if bad { theme.danger } else { theme.fg })
                    .child(SharedString::from(line)),
            )
            .when_some(session, |row, session| {
                row.child(controls::button(
                    style,
                    &format!("automation-run-thread-{index}"),
                    &tr!("Open thread"),
                    true,
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(super::AutomationsEvent::OpenThread(session));
                    }),
                ))
            })
            .into_any_element()
    }

    /// The webhook's URL and secret, shown once.
    fn secret_card(&self, secret: &super::Secret, cx: &mut Context<Self>) -> AnyElement {
        let style = Style {
            theme: &self.theme,
            metrics: &self.metrics,
        };
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .debug_selector(|| "automations-secret".into())
            .flex()
            .flex_col()
            .gap(metrics.spacing4())
            .p(metrics.spacing5())
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(theme.accent)
            .child(muted(
                self,
                tr!("In GitHub: Settings → Webhooks → Add webhook. Use this URL, content type application/json, and this secret. It is shown once; make a new one if you lose it."),
            ))
            .child(div().text_size(metrics.font_footnote()).child(SharedString::from(secret.url.clone())))
            .child(div().text_size(metrics.font_footnote()).child(SharedString::from(secret.secret.clone())))
            .child(
                div()
                    .flex()
                    .gap(metrics.spacing4())
                    .child(controls::button(
                        style,
                        "automation-copy-secret-url",
                        &tr!("Copy URL"),
                        true,
                        cx.listener({
                            let url = secret.url.clone();
                            move |view, _, _, cx| view.copy(&url, &tr!("the URL"), cx)
                        }),
                    ))
                    .child(controls::button(
                        style,
                        "automation-copy-secret",
                        &tr!("Copy secret"),
                        true,
                        cx.listener({
                            let secret = secret.secret.clone();
                            move |view, _, _, cx| view.copy(&secret, &tr!("the secret"), cx)
                        }),
                    ))
                    .child(controls::button(
                        style,
                        "automation-secret-done",
                        &tr!("Done"),
                        true,
                        cx.listener(|view, _, _, cx| {
                            view.secret = None;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}

/// The start of a long text, on one line.
fn excerpt(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 240 {
        format!("{}…", flat.chars().take(240).collect::<String>())
    } else {
        flat
    }
}
