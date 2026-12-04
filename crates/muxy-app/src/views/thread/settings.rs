//! The controls under a thread's message box: its model, reasoning effort,
//! fast mode and access, as T3 Code shows them. A draft keeps the choices for
//! its first prompt; a running thread sends them to the server, which uses
//! them from the next turn on.

use gpui::{
    AnyElement, AppContext, Context, Corner, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, anchored, deferred, div, point,
    prelude::FluentBuilder, px,
};
use muxy_protocol::{AgentAccess, AgentModel, ThreadSettings};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::ThreadView;

/// The settings menu that is open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Menu {
    Model,
    Effort,
    Access,
}

const ACCESS: [AgentAccess; 3] = [
    AgentAccess::Ask,
    AgentAccess::AcceptEdits,
    AgentAccess::Full,
];

fn access_label(access: AgentAccess) -> SharedString {
    match access {
        AgentAccess::AcceptEdits => tr!("Edit files"),
        AgentAccess::Full => tr!("Full access"),
        _ => tr!("Ask first"),
    }
}

pub(crate) fn effort_label(effort: &str) -> SharedString {
    match effort {
        "low" => tr!("Low"),
        "medium" => tr!("Medium"),
        "high" => tr!("High"),
        "xhigh" => tr!("Extra High"),
        "max" => tr!("Max"),
        "minimal" => tr!("Minimal"),
        other => SharedString::from(other.to_owned()),
    }
}

/// `settings` with an effort and fast mode `model` takes; others fall back
/// to the model's defaults.
fn fit(mut settings: ThreadSettings, model: Option<&AgentModel>) -> ThreadSettings {
    if let Some(model) = model {
        if settings
            .effort
            .as_ref()
            .is_some_and(|effort| !model.efforts.contains(effort))
        {
            settings.effort = None;
        }
        settings.fast &= model.fast;
    }
    settings
}

impl ThreadView {
    /// The models the thread's agent offers, as the server lists them.
    pub(crate) fn set_models(&mut self, models: Vec<AgentModel>, cx: &mut Context<Self>) {
        if self.models != models {
            self.models = models;
            cx.notify();
        }
    }

    /// Whether the thread's agent has a plan mode, as the server lists it.
    pub(crate) fn set_plan_supported(&mut self, supported: bool, cx: &mut Context<Self>) {
        if self.plan_mode.supported != supported {
            self.plan_mode.supported = supported;
            cx.notify();
        }
    }

    /// The settings the next turn uses.
    pub(crate) fn settings(&self) -> ThreadSettings {
        if let Some(requested) = &self.requested {
            return requested.clone();
        }
        if self.config.session.is_some()
            && let Some(settings) = self
                .transcript
                .settings()
                .or_else(|| self.info.as_ref().and_then(|info| info.settings.as_ref()))
        {
            return settings.clone();
        }
        ThreadSettings {
            model: self
                .info
                .as_ref()
                .and_then(|info| info.model.clone())
                .or_else(|| self.config.model.clone()),
            effort: self.config.effort.clone(),
            fast: self.config.fast,
            access: self.config.access,
            plan: self.config.plan,
        }
    }

    /// The settings the server last told of.
    fn server_settings(&self) -> Option<ThreadSettings> {
        self.transcript
            .settings()
            .or_else(|| self.info.as_ref().and_then(|info| info.settings.as_ref()))
            .cloned()
    }

    /// The model the settings name, or the agent's default.
    fn model_of(&self, settings: &ThreadSettings) -> Option<&AgentModel> {
        match &settings.model {
            Some(id) => self.models.iter().find(|model| &model.id == id),
            None => self.models.first(),
        }
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        if self.menu == Some(Menu::Model) {
            cx.emit(super::ThreadViewEvent::ModelsWanted);
        }
        cx.notify();
    }

    pub(super) fn change_settings(
        &mut self,
        change: impl FnOnce(&mut ThreadSettings),
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        let mut settings = self.settings();
        change(&mut settings);
        let model = self.model_of(&settings).cloned();
        let settings = fit(settings, model.as_ref());
        if settings == self.settings() {
            cx.notify();
            return;
        }
        let Some(session) = self.config.session else {
            // A draft starts with them.
            self.config.model = settings.model;
            self.config.effort = settings.effort;
            self.config.fast = settings.fast;
            self.config.access = settings.access;
            self.config.plan = settings.plan;
            cx.notify();
            return;
        };
        let Some(client) = self.client.clone() else {
            self.error = Some(tr!("Not connected to the server.").to_string());
            cx.notify();
            return;
        };
        self.requested = Some(settings.clone());
        self.error = None;
        let task = cx.background_spawn(async move { client.configure_thread(session, settings) });
        cx.spawn(async move |this, cx| {
            let configured = task.await;
            let _ = this.update(cx, |view, cx| {
                match configured {
                    Err(error) => {
                        view.requested = None;
                        view.error = Some(error.to_string());
                    }
                    // The server had them already, so no record follows.
                    Ok(()) if view.server_settings() == view.requested => {
                        view.requested = None;
                    }
                    Ok(()) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The model, effort, fast mode and access buttons.
    pub(super) fn settings_controls(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let settings = self.settings();
        let model = self.model_of(&settings);
        let mut controls = Vec::new();
        let model_label = model.map_or_else(
            || {
                settings
                    .model
                    .clone()
                    .map_or_else(|| tr!("Default model"), SharedString::from)
            },
            |model| SharedString::from(model.label.clone()),
        );
        controls.push(self.pill(
            Menu::Model,
            &model_label,
            !self.models.is_empty(),
            Self::model_menu,
            cx,
        ));
        if let Some(model) = model.filter(|model| !model.efforts.is_empty()) {
            let effort = settings
                .effort
                .clone()
                .or_else(|| model.default_effort.clone())
                .unwrap_or_default();
            controls.push(self.pill(
                Menu::Effort,
                &effort_label(&effort),
                true,
                Self::effort_menu,
                cx,
            ));
        }
        if model.is_some_and(|model| model.fast) {
            controls.push(self.fast_toggle(settings.fast, cx));
        }
        if self.plan_mode.supported {
            controls.push(self.plan_toggle(settings.plan, cx));
        }
        // A new thread's access sits under its message box instead.
        if !self.is_draft() {
            controls.push(self.access_control(cx));
        }
        controls
    }

    /// The access button.
    pub(super) fn access_control(&self, cx: &mut Context<Self>) -> AnyElement {
        self.pill(
            Menu::Access,
            &access_label(self.settings().access),
            true,
            Self::access_menu,
            cx,
        )
    }

    /// A button that opens `menu` above it.
    fn pill(
        &self,
        menu: Menu,
        label: &SharedString,
        enabled: bool,
        items: impl Fn(&Self) -> Vec<Item>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let open = self.menu == Some(menu);
        let id = format!("thread-settings-{menu:?}").to_lowercase();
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
            .text_size(metrics.font_footnote())
            .text_color(if open { theme.fg } else { theme.fg_muted })
            .when(open, |button| button.bg(theme.hover))
            .child(label.clone())
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover).text_color(theme.fg))
                    .on_click(cx.listener(move |view, _, _, cx| view.toggle_menu(menu, cx)))
                    .child(IconGlyph::new(
                        Icon::ChevronDown,
                        metrics.icon_xs(),
                        theme.fg_muted,
                    ))
            });
        let mut wrapper = div().relative().flex_none().child(button);
        if open {
            wrapper = wrapper.child(
                deferred(
                    anchored()
                        .anchor(Corner::BottomLeft)
                        .offset(point(px(0.0), -metrics.spacing2()))
                        .snap_to_window_with_margin(px(8.0))
                        .child(self.menu_panel(&id, items(self), cx)),
                )
                .with_priority(1),
            );
        }
        wrapper.into_any_element()
    }

    fn fast_toggle(&self, on: bool, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id("thread-settings-fast")
            .debug_selector(|| "thread-settings-fast".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(metrics.spacing2())
            .h(metrics.control_small())
            .px(metrics.spacing4())
            .rounded(metrics.radius_md())
            .cursor_pointer()
            .text_size(metrics.font_footnote())
            .text_color(if on { theme.accent } else { theme.fg_muted })
            .when(on, |button| button.bg(theme.accent_soft))
            .hover(|style| style.bg(theme.hover))
            .on_click(cx.listener(move |view, _, _, cx| {
                view.change_settings(|settings| settings.fast = !on, cx);
            }))
            .child(IconGlyph::new(
                Icon::Gauge,
                metrics.icon_sm(),
                if on { theme.accent } else { theme.fg_muted },
            ))
            .child(tr!("Fast"))
            .into_any_element()
    }

    /// Plan mode: the agent explores and proposes a plan instead of
    /// changing anything. A running thread takes it from its next turn.
    fn plan_toggle(&self, on: bool, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id("thread-settings-plan")
            .debug_selector(|| "thread-settings-plan".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(metrics.spacing2())
            .h(metrics.control_small())
            .px(metrics.spacing4())
            .rounded(metrics.radius_md())
            .cursor_pointer()
            .text_size(metrics.font_footnote())
            .text_color(if on { theme.accent } else { theme.fg_muted })
            .when(on, |button| button.bg(theme.accent_soft))
            .hover(|style| style.bg(theme.hover))
            .on_click(cx.listener(move |view, _, _, cx| {
                view.change_settings(|settings| settings.plan = !on, cx);
            }))
            .child(IconGlyph::new(
                Icon::Checklist,
                metrics.icon_sm(),
                if on { theme.accent } else { theme.fg_muted },
            ))
            .child(tr!("Plan"))
            .into_any_element()
    }

    fn menu_panel(&self, id: &str, items: Vec<Item>, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id(SharedString::from(format!("{id}-menu")))
            .occlude()
            .flex()
            .flex_col()
            .min_w(metrics.scaled(200.0))
            .py(metrics.spacing2())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                view.menu = None;
                cx.notify();
            }))
            .children(items.into_iter().enumerate().map(|(index, item)| {
                let Item {
                    label,
                    detail,
                    checked,
                    change,
                } = item;
                div()
                    .id(SharedString::from(format!("{id}-item-{index}")))
                    .debug_selector({
                        let id = format!("{id}-item-{index}");
                        move || id
                    })
                    .flex()
                    .items_center()
                    .gap(metrics.spacing4())
                    .mx(metrics.spacing2())
                    .px(metrics.spacing4())
                    .py(metrics.spacing3())
                    .rounded(metrics.radius_md())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.hover))
                    .text_size(metrics.font_body())
                    .text_color(theme.fg)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        let change = change.clone();
                        view.change_settings(move |settings| change(settings), cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .w(metrics.icon_sm())
                            .when(checked, |slot| {
                                slot.child(IconGlyph::new(
                                    Icon::Check,
                                    metrics.icon_sm(),
                                    theme.accent,
                                ))
                            }),
                    )
                    .child(div().flex_1().child(label))
                    .children(detail.map(|detail| {
                        div()
                            .text_size(metrics.font_footnote())
                            .text_color(theme.fg_dim)
                            .child(detail)
                    }))
                    .into_any_element()
            }))
            .into_any_element()
    }

    fn model_menu(&self) -> Vec<Item> {
        let settings = self.settings();
        let current = self.model_of(&settings).map(|model| model.id.clone());
        self.models
            .iter()
            .enumerate()
            .map(|(index, model)| {
                let id = model.id.clone();
                Item {
                    label: model.label.clone().into(),
                    detail: (index == 0).then(|| tr!("Default")),
                    checked: current.as_ref() == Some(&model.id),
                    change: std::rc::Rc::new(move |settings| settings.model = Some(id.clone())),
                }
            })
            .collect()
    }

    fn effort_menu(&self) -> Vec<Item> {
        let settings = self.settings();
        let Some(model) = self.model_of(&settings) else {
            return Vec::new();
        };
        let current = settings
            .effort
            .clone()
            .or_else(|| model.default_effort.clone());
        model
            .efforts
            .iter()
            .map(|effort| {
                let value = effort.clone();
                Item {
                    label: effort_label(effort),
                    detail: (model.default_effort.as_ref() == Some(effort)).then(|| tr!("Default")),
                    checked: current.as_ref() == Some(effort),
                    change: std::rc::Rc::new(move |settings| {
                        settings.effort = Some(value.clone());
                    }),
                }
            })
            .collect()
    }

    fn access_menu(&self) -> Vec<Item> {
        let current = self.settings().access;
        ACCESS
            .into_iter()
            .map(|access| Item {
                label: access_label(access),
                detail: Some(match access {
                    AgentAccess::Ask => tr!("Asks before edits and commands"),
                    AgentAccess::AcceptEdits => tr!("Asks before commands"),
                    _ => tr!("Never asks"),
                }),
                checked: current == access,
                change: std::rc::Rc::new(move |settings| settings.access = access),
            })
            .collect()
    }
}

/// One choice of a settings menu.
struct Item {
    label: SharedString,
    detail: Option<SharedString>,
    checked: bool,
    change: std::rc::Rc<dyn Fn(&mut ThreadSettings)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus() -> AgentModel {
        AgentModel {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            efforts: vec!["low".into(), "medium".into(), "max".into()],
            default_effort: Some("medium".into()),
            fast: true,
        }
    }

    #[test]
    fn a_model_keeps_only_the_effort_and_speed_it_has() {
        let settings = ThreadSettings {
            model: Some("claude-sonnet-5-5".into()),
            effort: Some("max".into()),
            fast: true,
            access: AgentAccess::Full,
            plan: false,
        };
        assert_eq!(fit(settings.clone(), Some(&opus())), settings);
        let sonnet = AgentModel {
            efforts: vec!["low".into(), "high".into()],
            fast: false,
            ..opus()
        };
        let fitted = fit(settings.clone(), Some(&sonnet));
        assert_eq!((fitted.effort, fitted.fast), (None, false));
        assert_eq!(fit(settings.clone(), None), settings);
    }
}
