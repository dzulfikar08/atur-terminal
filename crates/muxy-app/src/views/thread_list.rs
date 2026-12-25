//! The Threads sidebar: every agent thread as a card, as T3 Code lists
//! them. Cards on top: threads that need you, then idle ones. Working and
//! Settled fold at the bottom of the sidebar; each card can be settled.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, div, px,
};
use muxy_app_core::Project;
use muxy_protocol::{AgentState, ThreadListing};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::theme::{contrasting_foreground, parse_hex};
use muxy_ui::tr;

use crate::model::AppModel;
use crate::model::thread_imports::ago;
use crate::model::thread_list::{ListedThread, SETTLED_PAGE, ThreadGroup, section_picks};

/// The tallest the Working and Settled sections grow before they scroll.
const SECTIONS_MAX_HEIGHT: f32 = 300.0;

pub(super) fn contents(model: &AppModel, cx: &mut Context<AppModel>) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    let threads = model.listed_threads();
    let now = now_ms();
    let active = model.active_thread();
    let mut top = div()
        .id("thread-list-scroll")
        .track_scroll(&model.threads.list.top_scroll)
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .gap(m.spacing1())
        .px(m.spacing3())
        .pt(m.spacing5())
        .pb(m.spacing3());
    // Threads that need you first, then the idle ones, each most recent first.
    let on_top: Vec<_> = [ThreadGroup::NeedsYou, ThreadGroup::Recent]
        .into_iter()
        .flat_map(|group| threads.iter().filter(move |thread| thread.group == group))
        .collect();
    let mut top_active = None;
    if threads.is_empty() {
        top = top.child(
            div()
                .px(m.spacing5())
                .py(m.spacing4())
                .text_size(m.font_body())
                .text_color(theme.fg_dim)
                .child(tr!("No threads yet")),
        );
    }
    for (ix, thread) in on_top.iter().enumerate() {
        if is_active(thread, active) {
            top_active = Some(ix);
        }
        top = top.child(card(thread, now, is_active(thread, active), model, cx));
    }
    let mut sections = div()
        .id("thread-list-sections")
        .track_scroll(&model.threads.list.sections_scroll)
        .debug_selector(|| "thread-list-sections".into())
        .flex()
        .flex_col()
        .flex_none()
        .max_h(m.scaled(SECTIONS_MAX_HEIGHT))
        .overflow_y_scroll()
        .gap(m.spacing1())
        .px(m.spacing3())
        .pb(m.spacing3())
        .border_t_1()
        .border_color(theme.border);
    let mut sections_active = None;
    let mut child_ix = 0;
    for group in [ThreadGroup::Working, ThreadGroup::Settled] {
        let in_group: Vec<_> = threads
            .iter()
            .filter(|thread| thread.group == group)
            .collect();
        let open = model.thread_group_open(group);
        sections = sections.child(group_header(group, in_group.len(), open, model, cx));
        child_ix += 1;
        let limit = if open && group == ThreadGroup::Settled {
            model.threads.list.settled_shown.max(SETTLED_PAGE)
        } else {
            usize::MAX
        };
        let active_pos = in_group.iter().position(|thread| is_active(thread, active));
        let picks = section_picks(in_group.len(), open, limit, active_pos);
        for &pos in &picks {
            if Some(pos) == active_pos {
                sections_active = Some(child_ix);
            }
            sections = sections.child(card(in_group[pos], now, Some(pos) == active_pos, model, cx));
            child_ix += 1;
        }
        if open && picks.len() < in_group.len() {
            sections = sections.child(show_more(in_group.len() - picks.len(), model, cx));
            child_ix += 1;
        }
    }
    scroll_to_open(model, active, top_active, sections_active);
    div()
        .debug_selector(|| "thread-list".into())
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(top)
        // Pinned to the bottom, like T3 Code; scrolls on its own when open.
        // Always there, so the sections never seem to vanish.
        .child(sections)
        .into_any_element()
}

/// Scrolls the list holding the open thread's card (at child `top` or
/// `sections`) to it, once each time the open thread changes or its card
/// moves between the two lists (a finished turn moves it from Working to the
/// top). A card already in view stays put: gpui scrolls only as far as needed.
fn scroll_to_open(
    model: &AppModel,
    active: Option<(muxy_app_core::ServerId, muxy_protocol::SessionId)>,
    top: Option<usize>,
    sections: Option<usize>,
) {
    let list = &model.threads.list;
    let Some(open) = active else {
        list.scrolled_to.set(None);
        return;
    };
    let (handle, ix, on_top) = match (top, sections) {
        (Some(ix), _) => (&list.top_scroll, ix, true),
        (None, Some(ix)) => (&list.sections_scroll, ix, false),
        // Not listed (yet, or filtered out): scroll once it shows.
        (None, None) => {
            list.scrolled_to.set(None);
            return;
        }
    };
    if list.scrolled_to.get() == Some((open, on_top)) {
        return;
    }
    handle.scroll_to_item(ix);
    list.scrolled_to.set(Some((open, on_top)));
}

fn is_active(
    thread: &ListedThread<'_>,
    active: Option<(muxy_app_core::ServerId, muxy_protocol::SessionId)>,
) -> bool {
    active == Some((thread.server, thread.listing.session))
}

fn show_more(hidden: usize, model: &AppModel, cx: &mut Context<AppModel>) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    div()
        .id("thread-list-more")
        .debug_selector(|| "thread-list-more".into())
        .px(m.spacing5())
        .py(m.spacing4())
        .rounded(m.radius_md())
        .cursor_pointer()
        .hover(|style| style.bg(theme.hover))
        .text_size(m.font_body())
        .text_color(theme.fg_muted)
        .on_click(cx.listener(|model, _, _, cx| model.show_more_settled(cx)))
        .child(tr!("Show %@ More", &hidden.to_string()))
        .into_any_element()
}

fn group_header(
    group: ThreadGroup,
    count: usize,
    open: bool,
    model: &AppModel,
    cx: &mut Context<AppModel>,
) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    let (key, label) = match group {
        ThreadGroup::Working => ("working", tr!("Working")),
        ThreadGroup::Settled => ("settled", tr!("Settled")),
        ThreadGroup::NeedsYou | ThreadGroup::Recent => {
            unreachable!("only Working and Settled have headers")
        }
    };
    div()
        .id(SharedString::from(format!("thread-group-{key}")))
        .debug_selector(move || format!("thread-group-{key}"))
        .flex()
        .items_center()
        .gap(m.spacing3())
        .mt(m.spacing3())
        .px(m.spacing5())
        .py(m.spacing4())
        .rounded(m.radius_md())
        .cursor_pointer()
        .hover(|style| style.bg(theme.hover))
        .text_size(m.font_body())
        .text_color(theme.fg_muted)
        .on_click(cx.listener(move |model, _, _, cx| {
            model.toggle_thread_group(group, cx);
        }))
        .child(div().flex_1().child(label))
        .child(count.to_string())
        .child(IconGlyph::new(
            if open {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            m.font_body(),
            theme.fg_muted,
        ))
        .into_any_element()
}

fn card(
    thread: &ListedThread<'_>,
    now: u64,
    shown: bool,
    model: &AppModel,
    cx: &mut Context<AppModel>,
) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    let listing = &thread.listing;
    let project = model
        .state
        .project(listing.project)
        .filter(|project| project.server_id == thread.server);
    let (session, project_id, provider) = (listing.session, listing.project, listing.provider);
    let id = format!("thread-card-{}-{}", thread.server, session.get());
    let title = if listing.title.trim().is_empty() {
        tr!("New thread").to_string()
    } else {
        listing.title.clone()
    };
    let needs_you = thread.group == ThreadGroup::NeedsYou;
    let settled = thread.group == ThreadGroup::Settled;
    let working = listing.state == AgentState::Working;
    let server = thread.server;
    let group_name = SharedString::from(format!("{id}-group"));
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector({
            let id = id.clone();
            move || id
        })
        .flex()
        .flex_col()
        .group(group_name.clone())
        .gap(m.spacing2())
        .px(m.spacing5())
        .py(m.spacing4())
        .rounded(m.radius_lg())
        .cursor_pointer()
        .when(shown, |card| card.bg(theme.surface))
        .hover(|style| style.bg(theme.hover))
        .on_click(cx.listener(move |model, _, _, cx| {
            model.show_thread(project_id, session, provider, cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(m.spacing3())
                .text_size(m.font_footnote())
                .children(project.map(|project| badge(project, model)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(theme.fg_muted)
                        .child(project.map_or_default(|project| model.project_title(project))),
                )
                .when(listing.updated > 0, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_color(theme.fg_dim)
                            .child(ago(now.saturating_sub(listing.updated))),
                    )
                })
                .when(!working, |row| {
                    row.child(settle_button(
                        &id, group_name, server, session, settled, model, cx,
                    ))
                }),
        )
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_size(m.font_emphasis())
                .when(needs_you || shown, |title| {
                    title.font_weight(FontWeight::SEMIBOLD)
                })
                .text_color(if needs_you || shown {
                    theme.fg
                } else {
                    theme.fg_muted
                })
                .child(title),
        )
        .children(parent_line(thread, model))
        .child(card_footer(thread, &id, model))
        .into_any_element()
}

/// "↳ Title" on the card of a thread another one delegated to.
fn parent_line(thread: &ListedThread<'_>, model: &AppModel) -> Option<AnyElement> {
    let title = model.listed_title(thread.server, thread.listing.parent?)?;
    Some(
        div()
            .min_w(px(0.0))
            .truncate()
            .text_size(model.metrics.font_footnote())
            .text_color(model.theme.fg_dim)
            .child(SharedString::from(format!("↳ {title}")))
            .into_any_element(),
    )
}

/// The card's last row: the server it runs on, its state and its agent.
fn card_footer(thread: &ListedThread<'_>, id: &str, model: &AppModel) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    let (listing, provider) = (thread.listing, thread.listing.provider);
    div()
        .flex()
        .items_center()
        .gap(m.spacing3())
        .text_size(m.font_footnote())
        .text_color(theme.fg_dim)
        .child(IconGlyph::new(Icon::Cpu, m.font_footnote(), theme.fg_dim))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .child(model.server_label(thread.server)),
        )
        .children(pull_request_glyph(id, listing, model))
        .children(state_glyph(id, listing, model))
        .child(super::tab_activity::provider_icon(
            provider,
            m.icon_md(),
            model,
        ))
        .into_any_element()
}

/// "Settle" on a card, or "Unsettle" on a settled one; shown while the
/// pointer is over the card.
fn settle_button(
    id: &str,
    group: SharedString,
    server: muxy_app_core::ServerId,
    session: muxy_protocol::SessionId,
    settled: bool,
    model: &AppModel,
    cx: &mut Context<AppModel>,
) -> AnyElement {
    let m = model.metrics;
    let theme = &model.theme;
    let id = format!("{id}-settle");
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .flex_none()
        .invisible()
        .group_hover(group, Styled::visible)
        .flex()
        .items_center()
        .gap(m.spacing2())
        .px(m.spacing3())
        .rounded(m.radius_sm())
        .cursor_pointer()
        .text_color(theme.fg_muted)
        .hover(|style| style.bg(theme.hover).text_color(theme.fg))
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |model, _, _, cx| {
            cx.stop_propagation();
            model.set_thread_settled(server, session, !settled, cx);
        }))
        .when(!settled, |button| {
            button.child(IconGlyph::new(
                Icon::Check,
                m.font_footnote(),
                theme.fg_muted,
            ))
        })
        .child(if settled {
            tr!("Unsettle")
        } else {
            tr!("Settle")
        })
        .into_any_element()
}

/// The thread's latest pull request: an icon for its state, its number, and a
/// mark for failed or running checks, as last read.
fn pull_request_glyph(id: &str, listing: &ThreadListing, model: &AppModel) -> Option<AnyElement> {
    use muxy_protocol::CheckState;
    let badge = listing.pull_request?;
    let m = model.metrics;
    let theme = &model.theme;
    let color = crate::views::pr_state::tone(theme, badge.state);
    // The checks have their own mark, so a failing open pull request is not
    // mistaken for a closed one.
    let checks = badge.checks.and_then(|state| match state {
        CheckState::Failed => Some((Icon::CircleX, theme.danger)),
        CheckState::Pending => Some((Icon::Clock, theme.warning)),
        _ => None,
    });
    let selector = format!("{id}-pull-request");
    Some(
        div()
            .debug_selector(move || selector)
            .flex_none()
            .flex()
            .items_center()
            .gap(m.spacing1())
            .text_size(m.font_caption())
            .text_color(color)
            .child(IconGlyph::new(
                crate::views::pr_state::icon(badge.state),
                m.font_caption(),
                color,
            ))
            .child(SharedString::from(format!("#{}", badge.number)))
            .when_some(checks, |row, (icon, color)| {
                row.child(IconGlyph::new(icon, m.font_caption(), color))
            })
            .into_any_element(),
    )
}

/// A spinner while it works, a word when it needs you, the background tasks
/// that run after its turn, nothing otherwise.
fn state_glyph(id: &str, listing: &ThreadListing, model: &AppModel) -> Option<AnyElement> {
    let m = model.metrics;
    let theme = &model.theme;
    let label = |text: SharedString, color: gpui::Hsla| {
        div()
            .flex_none()
            .text_size(m.font_caption())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(color)
            .child(text)
            .into_any_element()
    };
    match listing.state {
        AgentState::Working => Some(super::tab_activity::spinner(
            format!("{id}-spinner"),
            m.icon_sm(),
            model,
        )),
        AgentState::Blocked => Some(label(tr!("Needs input"), theme.warning)),
        _ if listing.background > 0 => {
            let selector = format!("{id}-background");
            Some(
                div()
                    .debug_selector(move || selector)
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(m.spacing2())
                    .text_size(m.font_caption())
                    .child(IconGlyph::new(Icon::Clock, m.font_caption(), theme.fg_dim))
                    .child(tr!("%lld in background", i64::from(listing.background)))
                    .into_any_element(),
            )
        }
        AgentState::Done => Some(label(tr!("Finished"), theme.accent)),
        _ => None,
    }
}

/// The project's logo, icon or initial, small.
fn badge(project: &Project, model: &AppModel) -> AnyElement {
    let m = model.metrics;
    let size = m.icon_md();
    if let Some((_, logo)) = model.project_logos.get(&project.id) {
        return gpui::img(logo.clone())
            .flex_none()
            .size(size)
            .rounded(m.radius_sm())
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element();
    }
    let color = if project.home {
        model.theme.accent.to_rgb()
    } else {
        parse_hex(project.color.as_str()).unwrap_or(gpui::rgb(0x80_80_80))
    };
    let glyph = match project
        .icon
        .as_ref()
        .filter(|icon| !icon.starts_with("sf:"))
    {
        Some(icon) => icon.clone(),
        None => muxy_app_core::initial(&model.project_title(project)).to_uppercase(),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(size)
        .rounded(m.radius_sm())
        .bg(color)
        .text_size(m.font_xs())
        .font_weight(FontWeight::BOLD)
        .text_color(contrasting_foreground(color))
        .child(glyph)
        .into_any_element()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
