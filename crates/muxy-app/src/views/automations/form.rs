//! The form that makes or changes an automation.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement as _, Styled,
    Subscription, div,
};
use muxy_core::tr_key;
use muxy_ui::controls::{self, Choice, Style};
use muxy_ui::text_input::{InputEvent, InputStyle, TextInput};
use muxy_ui::theme::{Metrics, Theme};
use muxy_ui::tr;

use super::{AutomationsView, screens};
use crate::cloud::automation::{AGENTS, Draft, Fields, Trigger};

pub(super) struct Form {
    pub(super) draft: Draft,
    name: Entity<TextInput>,
    thread: Entity<TextInput>,
    model: Entity<TextInput>,
    prompt: Entity<TextInput>,
    time: Entity<TextInput>,
    timezone: Entity<TextInput>,
    events: Entity<TextInput>,
    pub(super) error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Form {
    pub(super) fn new(
        draft: Draft,
        fields: &Fields,
        theme: &Theme,
        metrics: Metrics,
        cx: &mut Context<AutomationsView>,
    ) -> Self {
        let make = |cx: &mut Context<AutomationsView>,
                    placeholder: &'static str,
                    text: &str,
                    multiline: bool| {
            let style = InputStyle::field(theme, &metrics);
            let text = text.to_owned();
            cx.new(|cx| {
                let input = TextInput::new(style, cx)
                    .with_placeholder_key(placeholder)
                    .with_text(text);
                if multiline { input.multiline() } else { input }
            })
        };
        let name = make(cx, tr_key!("What it is called"), &fields.name, false);
        let thread = make(
            cx,
            tr_key!("Thread number, or machine~number"),
            &fields.thread,
            false,
        );
        let model = make(cx, tr_key!("The agent's default"), &fields.model, false);
        let prompt = make(
            cx,
            tr_key!("What the agent should do"),
            &fields.prompt,
            true,
        );
        let time = make(cx, "09:00", &fields.time, false);
        let timezone = make(cx, "Asia/Jakarta", &fields.timezone, false);
        let events = make(
            cx,
            tr_key!("push, pull_request (empty for any)"),
            &fields.events,
            false,
        );
        let single = [&name, &thread, &model, &time, &timezone, &events];
        let mut subscriptions: Vec<Subscription> = single
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |view, _, event, cx| match event {
                    InputEvent::Submitted => view.save(cx),
                    InputEvent::Cancelled => view.back(cx),
                    InputEvent::Changed => view.form_edited(cx),
                })
            })
            .collect();
        subscriptions.push(cx.subscribe(&prompt, |view, _, event, cx| match event {
            InputEvent::Cancelled => view.back(cx),
            InputEvent::Changed => view.form_edited(cx),
            InputEvent::Submitted => {}
        }));
        Self {
            draft,
            name,
            thread,
            model,
            prompt,
            time,
            timezone,
            events,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// The texts typed so far.
    pub(super) fn fields(&self, cx: &App) -> Fields {
        let text = |input: &Entity<TextInput>| input.read(cx).text().to_owned();
        Fields {
            name: text(&self.name),
            thread: text(&self.thread),
            model: text(&self.model),
            prompt: text(&self.prompt),
            time: text(&self.time),
            timezone: text(&self.timezone),
            events: text(&self.events),
        }
    }
}

impl AutomationsView {
    fn form_edited(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            form.error = None;
        }
        cx.notify();
    }

    /// Changes the draft, then draws again.
    fn edit_draft(&mut self, change: impl FnOnce(&mut Draft), cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            change(&mut form.draft);
            form.error = None;
        }
        cx.notify();
    }

    fn use_open_thread(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(form)) = (self.active_thread, &self.form) else {
            return;
        };
        let input = form.thread.clone();
        input.update(cx, |input, cx| input.set_text(session.to_string(), cx));
    }
}

fn labeled(style: Style, label: &str, control: AnyElement) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(style.metrics.spacing3())
        .child(
            div()
                .text_size(style.metrics.font_footnote())
                .text_color(style.theme.fg_muted)
                .child(SharedString::from(label.to_owned())),
        )
        .child(control)
}

fn choices(items: &[(&str, SharedString)]) -> Vec<Choice> {
    items
        .iter()
        .map(|(value, label)| Choice::new(*value, label.to_string()))
        .collect()
}

/// A row of buttons that wraps, for the machines and the days.
fn chips(
    style: Style,
    id: &str,
    items: Vec<(String, String, bool)>,
    cx: &mut Context<AutomationsView>,
    on_click: impl Fn(&mut AutomationsView, &str, &mut Context<AutomationsView>) + Clone + 'static,
) -> AnyElement {
    let Style { theme, metrics } = style;
    let mut row = div().flex().flex_row().flex_wrap().gap(metrics.spacing3());
    for (key, label, selected) in items {
        let handler = on_click.clone();
        let value = key.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("automation-{id}-{key}")))
                .h(metrics.control_medium())
                .px(metrics.spacing5())
                .flex()
                .items_center()
                .rounded(metrics.radius_sm())
                .border_1()
                .border_color(if selected { theme.accent } else { theme.border })
                .when(selected, |chip| chip.bg(theme.accent))
                .text_size(metrics.font_footnote())
                .text_color(if selected {
                    theme.accent_foreground
                } else {
                    theme.fg
                })
                .cursor_pointer()
                .hover(|hover| hover.opacity(0.85))
                .on_click(cx.listener(move |view, _, _, cx| handler(view, &value, cx)))
                .child(SharedString::from(label)),
        );
    }
    row.into_any_element()
}

pub(super) fn render(view: &AutomationsView, cx: &mut Context<AutomationsView>) -> AnyElement {
    let Some(form) = &view.form else {
        return div().into_any_element();
    };
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    let (theme, metrics) = (&view.theme, &view.metrics);
    let editing = form.draft.id.is_some();
    div()
        .flex()
        .flex_col()
        .gap(metrics.spacing6())
        .child(
            div()
                .text_size(metrics.font_headline())
                .font_weight(FontWeight::SEMIBOLD)
                .child(if editing {
                    tr!("Edit automation")
                } else {
                    tr!("New automation")
                }),
        )
        .child(labeled(
            style,
            &tr!("Name"),
            controls::text_field(style, "automation-name", &form.name, None),
        ))
        .when(!editing, |column| {
            column.child(trigger_choice(view, form, cx))
        })
        .child(trigger_fields(view, form, cx))
        .child(machine_choice(view, form, cx))
        .child(destination(view, form, cx))
        .child(agent_fields(view, form, cx))
        .child(labeled(
            style,
            &tr!("Prompt"),
            controls::text_area(style, "automation-prompt", &form.prompt, Some(110.0)),
        ))
        .when_some(form.error.clone(), |column, error| {
            column.child(
                div()
                    .text_size(metrics.font_footnote())
                    .text_color(theme.danger)
                    .child(SharedString::from(error)),
            )
        })
        .child(buttons(view, cx))
        .into_any_element()
}

fn trigger_choice(
    view: &AutomationsView,
    form: &Form,
    cx: &mut Context<AutomationsView>,
) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    let items = choices(&[("schedule", tr!("Schedule")), ("webhook", tr!("Webhook"))]);
    labeled(
        style,
        &tr!("When"),
        controls::segmented(
            style,
            "automation-trigger",
            &items,
            form.draft.trigger.key(),
            {
                let view = cx.weak_entity();
                move |value, _, cx| {
                    let value = value.to_string();
                    let _ = view.update(cx, |view, cx| {
                        let trigger = Trigger::parse(&value).unwrap_or(Trigger::Schedule);
                        view.edit_draft(
                            |draft| {
                                draft.trigger = trigger;
                                if trigger != Trigger::Schedule && draft.access == "full" {
                                    draft.access = "edits".into();
                                }
                            },
                            cx,
                        );
                    });
                }
            },
        ),
    )
    .into_any_element()
}

fn trigger_fields(
    view: &AutomationsView,
    form: &Form,
    cx: &mut Context<AutomationsView>,
) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    let metrics = &view.metrics;
    let note = |text: SharedString| {
        div()
            .text_size(metrics.font_footnote())
            .text_color(view.theme.fg_muted)
            .child(text)
    };
    match form.draft.trigger {
        Trigger::Schedule if form.draft.once => div()
            .flex()
            .flex_col()
            .gap(metrics.spacing4())
            .child(note(tr!("This runs once. Change its time on the web.")))
            .child(screens::web_button(view, cx))
            .into_any_element(),
        Trigger::Schedule => {
            let days: Vec<(String, String, bool)> = (0..7)
                .map(|day| {
                    (
                        day.to_string(),
                        screens::day_label(day).to_string(),
                        form.draft.days[day],
                    )
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(metrics.spacing5())
                .child(
                    div()
                        .flex()
                        .gap(metrics.spacing5())
                        .child(labeled(
                            style,
                            &tr!("Time (24 hours)"),
                            controls::text_field(style, "automation-time", &form.time, Some(90.0)),
                        ))
                        .child(
                            labeled(
                                style,
                                &tr!("Time zone"),
                                controls::text_field(
                                    style,
                                    "automation-zone",
                                    &form.timezone,
                                    None,
                                ),
                            )
                            .flex_1(),
                        ),
                )
                .child(labeled(
                    style,
                    &tr!("Days"),
                    chips(style, "day", days, cx, |view, key, cx| {
                        if let Ok(day) = key.parse::<usize>() {
                            view.edit_draft(
                                |draft| {
                                    if let Some(on) = draft.days.get_mut(day) {
                                        *on = !*on;
                                    }
                                },
                                cx,
                            );
                        }
                    }),
                ))
                .into_any_element()
        }
        Trigger::Webhook => div()
            .flex()
            .flex_col()
            .gap(metrics.spacing4())
            .child(labeled(
                style,
                &tr!("GitHub events"),
                controls::text_field(style, "automation-events", &form.events, None),
            ))
            .child(note(tr!(
                "Payload filters and the delivery key are kept as they are; change them on the web."
            )))
            .into_any_element(),
        Trigger::Issue => div()
            .flex()
            .flex_col()
            .gap(metrics.spacing4())
            .child(note(tr!(
                "The workspace, project, state and label are changed on the web."
            )))
            .child(screens::web_button(view, cx))
            .into_any_element(),
    }
}

fn machine_choice(
    view: &AutomationsView,
    form: &Form,
    cx: &mut Context<AutomationsView>,
) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    if view.machines.is_empty() {
        return labeled(
            style,
            &tr!("Machine"),
            div()
                .text_size(view.metrics.font_footnote())
                .text_color(view.theme.fg_muted)
                .child(tr!("No machines are connected to your account yet."))
                .into_any_element(),
        )
        .into_any_element();
    }
    let items = view
        .machines
        .iter()
        .map(|machine| {
            let label = if machine.online {
                machine.name.clone()
            } else {
                tr!("%@ (offline)", &machine.name).to_string()
            };
            (machine.id.clone(), label, machine.id == form.draft.machine)
        })
        .collect();
    labeled(
        style,
        &tr!("Machine"),
        chips(style, "machine", items, cx, |view, key, cx| {
            let key = key.to_owned();
            view.edit_draft(|draft| draft.machine = key, cx);
        }),
    )
    .into_any_element()
}

fn destination(
    view: &AutomationsView,
    form: &Form,
    cx: &mut Context<AutomationsView>,
) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    if form.draft.trigger == Trigger::Issue {
        return div().into_any_element();
    }
    let items = choices(&[
        ("new", tr!("A new thread")),
        ("continue", tr!("An existing thread")),
    ]);
    let weak = cx.weak_entity();
    let mut column = div()
        .flex()
        .flex_col()
        .gap(view.metrics.spacing4())
        .child(labeled(
            style,
            &tr!("Each run goes to"),
            controls::segmented(
                style,
                "automation-destination",
                &items,
                if form.draft.continues {
                    "continue"
                } else {
                    "new"
                },
                move |value, _, cx| {
                    let continues = value.as_ref() == "continue";
                    let _ = weak.update(cx, |view, cx| {
                        view.edit_draft(|draft| draft.continues = continues, cx);
                    });
                },
            ),
        ));
    if form.draft.continues {
        column = column.child(
            div()
                .flex()
                .items_center()
                .gap(view.metrics.spacing4())
                .child(controls::text_field(
                    style,
                    "automation-thread",
                    &form.thread,
                    None,
                ))
                .when(view.active_thread.is_some(), |row| {
                    row.child(controls::button(
                        style,
                        "automation-use-thread",
                        &tr!("Use the open thread"),
                        true,
                        cx.listener(|view, _, _, cx| view.use_open_thread(cx)),
                    ))
                }),
        );
    }
    column.into_any_element()
}

fn agent_fields(
    view: &AutomationsView,
    form: &Form,
    cx: &mut Context<AutomationsView>,
) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    let agents: Vec<Choice> = AGENTS
        .iter()
        .map(|(key, label)| Choice::new(*key, *label))
        .collect();
    let full_allowed = form.draft.trigger == Trigger::Schedule;
    let mut access = choices(&[
        ("ask", tr!("Ask first")),
        ("edits", tr!("Edit files")),
        ("full", tr!("Full access")),
    ]);
    if let Some(full) = access.iter_mut().find(|choice| choice.value == "full") {
        full.enabled = full_allowed;
    }
    let (weak_agent, weak_access) = (cx.weak_entity(), cx.weak_entity());
    div()
        .flex()
        .flex_col()
        .gap(view.metrics.spacing5())
        .child(labeled(
            style,
            &tr!("Agent"),
            controls::segmented(style, "automation-agent", &agents, &form.draft.agent, {
                move |value, _, cx| {
                    let value = value.to_string();
                    let _ = weak_agent.update(cx, |view, cx| {
                        view.edit_draft(|draft| draft.agent = value, cx);
                    });
                }
            }),
        ))
        .child(labeled(
            style,
            &tr!("Model"),
            controls::text_field(style, "automation-model", &form.model, None),
        ))
        .child(labeled(
            style,
            &tr!("Access"),
            controls::segmented(style, "automation-access", &access, &form.draft.access, {
                move |value, _, cx| {
                    let value = value.to_string();
                    let _ = weak_access.update(cx, |view, cx| {
                        view.edit_draft(|draft| draft.access = value, cx);
                    });
                }
            }),
        ))
        .when(!full_allowed, |column| {
            column.child(
                div()
                    .text_size(view.metrics.font_footnote())
                    .text_color(view.theme.fg_muted)
                    .child(tr!("Full access is only for schedules.")),
            )
        })
        .into_any_element()
}

fn buttons(view: &AutomationsView, cx: &mut Context<AutomationsView>) -> AnyElement {
    let style = Style {
        theme: &view.theme,
        metrics: &view.metrics,
    };
    div()
        .flex()
        .justify_end()
        .gap(view.metrics.spacing4())
        .child(controls::button(
            style,
            "automation-cancel",
            &tr!("Cancel"),
            true,
            cx.listener(|view, _, _, cx| view.back(cx)),
        ))
        .child(screens::primary(
            view,
            "automation-save",
            tr!("Save"),
            view.working == 0,
            cx.listener(|view, _, _, cx| view.save(cx)),
        ))
        .into_any_element()
}
