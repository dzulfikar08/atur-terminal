//! Completions in the message box: `/` at the start lists the agent's
//! commands and skills, `@` after a space or at the start lists the
//! thread's files. Up and Down choose, Enter or Tab puts the choice in,
//! Esc closes.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use muxy_protocol::AgentCommand;
use muxy_ui::tr;

use super::ThreadView;

/// The most choices shown.
const SHOWN: usize = 8;
/// The most files asked for.
const FILES: u16 = 40;

/// What the text before the caret asks to complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Trigger {
    /// `/query` at the start of the message.
    Command { query: String },
    /// `@query` at the start of a word.
    Mention { start: usize, query: String },
}

impl Trigger {
    /// Where the typed trigger starts, which a choice replaces up to the
    /// caret.
    fn start(&self) -> usize {
        match self {
            Self::Command { .. } => 0,
            Self::Mention { start, .. } => *start,
        }
    }
}

/// What `text` asks to complete with the caret at byte `caret`.
pub(crate) fn trigger(text: &str, caret: usize) -> Option<Trigger> {
    let before = text.get(..caret)?;
    // The word the caret ends: back to a space or the start.
    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let word = &before[word_start..];
    if word_start == 0
        && let Some(query) = word.strip_prefix('/')
        && !query.contains('/')
    {
        return Some(Trigger::Command {
            query: query.to_owned(),
        });
    }
    word.strip_prefix('@').map(|query| Trigger::Mention {
        start: word_start,
        query: query.to_owned(),
    })
}

/// The commands matching `query`: names starting with it first, then names
/// and descriptions holding it.
pub(crate) fn matching_commands<'a>(
    commands: &'a [AgentCommand],
    query: &str,
) -> Vec<&'a AgentCommand> {
    let query = query.to_lowercase();
    let mut starts: Vec<&AgentCommand> = Vec::new();
    let mut holds: Vec<&AgentCommand> = Vec::new();
    for command in commands {
        let name = command.name.to_lowercase();
        if name.starts_with(&query) {
            starts.push(command);
        } else if name.contains(&query) || command.description.to_lowercase().contains(&query) {
            holds.push(command);
        }
    }
    starts.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
    starts.extend(holds);
    starts
}

/// One choice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Choice {
    pub(crate) label: String,
    pub(crate) detail: String,
    /// What replaces the typed trigger.
    pub(crate) insert: String,
}

/// The open list of choices.
#[derive(Debug)]
pub(crate) struct Completion {
    pub(crate) trigger: Trigger,
    pub(crate) choices: Vec<Choice>,
    pub(crate) selected: usize,
}

impl ThreadView {
    /// The commands to offer: the running agent's, else the agent's own
    /// outside any project.
    fn commands(&self) -> Vec<AgentCommand> {
        if let Some(commands) = self.transcript.commands() {
            return commands.to_vec();
        }
        if let Some(info) = self.info.as_ref().filter(|info| !info.commands.is_empty()) {
            return info.commands.clone();
        }
        self.agent_commands.clone()
    }

    pub(crate) fn set_agent_commands(&mut self, commands: Vec<AgentCommand>) {
        self.agent_commands = commands;
    }

    /// Opens, updates or closes the list as the message box changes.
    pub(super) fn update_completion(&mut self, cx: &mut Context<Self>) {
        let (text, caret) = {
            let input = self.input.read(cx);
            (input.text().to_owned(), input.cursor_offset())
        };
        let Some(trigger) = trigger(&text, caret) else {
            self.close_completion(cx);
            return;
        };
        if self
            .completion
            .as_ref()
            .is_some_and(|open| open.trigger == trigger)
        {
            return;
        }
        match &trigger {
            Trigger::Command { query } => {
                let choices: Vec<Choice> = matching_commands(&self.commands(), query)
                    .into_iter()
                    .take(50)
                    .map(|command| Choice {
                        label: format!("/{}", command.name),
                        detail: if command.hint.is_empty() {
                            command.description.clone()
                        } else {
                            format!("{} · {}", command.hint, command.description)
                        },
                        insert: format!("/{} ", command.name),
                    })
                    .collect();
                self.show_choices(trigger, choices, cx);
            }
            Trigger::Mention { query, .. } => {
                let (Some(client), Some(session)) = (self.client.clone(), self.config.session)
                else {
                    // A new thread has no folder on the server to search yet.
                    self.close_completion(cx);
                    return;
                };
                self.finding += 1;
                let finding = self.finding;
                let query = query.clone();
                let task =
                    cx.background_spawn(async move { client.find_files(session, query, FILES) });
                cx.spawn(async move |view, cx| {
                    let found = task.await;
                    let _ = view.update(cx, |view, cx| {
                        // Only the latest search counts.
                        if view.finding != finding {
                            return;
                        }
                        let choices = found
                            .unwrap_or_default()
                            .into_iter()
                            .map(|path| {
                                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                                Choice {
                                    insert: format!("@{path} "),
                                    detail: path,
                                    label: name,
                                }
                            })
                            .collect();
                        view.show_choices(trigger, choices, cx);
                    });
                })
                .detach();
            }
        }
    }

    fn show_choices(&mut self, trigger: Trigger, choices: Vec<Choice>, cx: &mut Context<Self>) {
        self.completion = (!choices.is_empty()).then_some(Completion {
            trigger,
            choices,
            selected: 0,
        });
        cx.notify();
    }

    pub(super) fn close_completion(&mut self, cx: &mut Context<Self>) {
        self.finding += 1;
        if self.completion.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn completion_open(&self) -> bool {
        self.completion.is_some()
    }

    pub(super) fn move_completion(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(open) = self.completion.as_mut() {
            let count = open.choices.len();
            open.selected = open
                .selected
                .saturating_add_signed(by)
                .min(count.saturating_sub(1));
            cx.notify();
        }
    }

    /// Puts the chosen completion in place of the typed trigger.
    pub(super) fn accept_completion(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        let Some(open) = self.completion.take() else {
            return;
        };
        let Some(choice) = open.choices.get(index.unwrap_or(open.selected)) else {
            return;
        };
        let insert = choice.insert.clone();
        let start = open.trigger.start();
        // The caret may have moved since the list opened: only what it still
        // ends is replaced.
        let (text, caret) = {
            let input = self.input.read(cx);
            (input.text().to_owned(), input.cursor_offset())
        };
        if trigger(&text, caret).is_some_and(|now| now.start() == start) {
            self.input.update(cx, |input, cx| {
                input.replace_range(start..caret, &insert, cx);
            });
        }
        // The edit reopened it for the new text; what was chosen is done.
        self.close_completion(cx);
    }

    /// The list above the message box.
    pub(super) fn completion_list(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.completion.as_ref()?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let first = open
            .selected
            .saturating_sub(SHOWN - 1)
            .min(open.choices.len().saturating_sub(SHOWN));
        let mut list = div()
            .debug_selector(|| "thread-completion".into())
            .flex()
            .flex_col()
            .py(metrics.spacing1())
            .rounded(metrics.radius_md())
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg);
        for (index, choice) in open.choices.iter().enumerate().skip(first).take(SHOWN) {
            let selected = index == open.selected;
            list = list.child(
                div()
                    .id(SharedString::from(format!("thread-completion-{index}")))
                    .debug_selector(move || format!("thread-completion-{index}"))
                    .flex()
                    .items_center()
                    .gap(metrics.spacing3())
                    .px(metrics.spacing4())
                    .py(metrics.spacing1())
                    .cursor_pointer()
                    .when(selected, |row| row.bg(theme.hover))
                    .hover(|row| row.bg(theme.hover))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.accept_completion(Some(index), cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .text_size(metrics.font_footnote())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg)
                            .child(choice.label.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(metrics.font_caption())
                            .text_color(theme.fg_dim)
                            .child(choice.detail.clone()),
                    ),
            );
        }
        let hint = tr!("↑↓ to choose, Enter or Tab to insert, Esc to close");
        Some(
            list.child(
                div()
                    .px(metrics.spacing4())
                    .pt(metrics.spacing1())
                    .text_size(metrics.font_caption())
                    .text_color(theme.fg_dim)
                    .child(hint),
            )
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_at_the_start_and_at_after_a_space_open_completions() {
        assert_eq!(
            trigger("/rev", 4),
            Some(Trigger::Command {
                query: "rev".into()
            })
        );
        assert_eq!(trigger("say /rev", 8), None);
        assert_eq!(trigger("/review now", 11), None);
        assert_eq!(trigger("/usr/bin", 8), None);
        assert_eq!(
            trigger("look at @src/th", 15),
            Some(Trigger::Mention {
                start: 8,
                query: "src/th".into()
            })
        );
        assert_eq!(
            trigger("@", 1),
            Some(Trigger::Mention {
                start: 0,
                query: String::new()
            })
        );
        assert_eq!(trigger("mail me@x", 9), None);
        // Only the text before the caret counts.
        assert_eq!(trigger("@abc def", 8), None);
        assert_eq!(
            trigger("@abc def", 2),
            Some(Trigger::Mention {
                start: 0,
                query: "a".into()
            })
        );
    }

    #[test]
    fn commands_starting_with_the_query_come_first() {
        let command = |name: &str, description: &str| AgentCommand {
            name: name.into(),
            description: description.into(),
            hint: String::new(),
        };
        let commands = [
            command("pr-review", "Review a pull request"),
            command("review", "Review changes"),
            command("compact", "Clear history"),
        ];
        let names: Vec<&str> = matching_commands(&commands, "rev")
            .into_iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, ["review", "pr-review"]);
        assert_eq!(matching_commands(&commands, "").len(), 3);
        assert!(matching_commands(&commands, "zzz").is_empty());
    }
}
