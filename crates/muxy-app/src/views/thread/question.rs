//! The card that lets the user answer what the agent asks: option buttons
//! (toggles when several may be chosen), a field for an answer of their own,
//! and Submit or Decline for the whole question.

use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, div, prelude::FluentBuilder,
    px,
};
use muxy_protocol::{QuestionAnswer, QuestionRequest};
use muxy_ui::text_input::{InputEvent, InputStyle, TextInput};
use muxy_ui::tr;

use super::ThreadView;

/// The tallest the card grows before it scrolls, at the default text size.
const MAX_HEIGHT: f32 = 360.0;

/// What the user has chosen and typed for the question the agent waits for.
pub(super) struct QuestionForm {
    /// [`QuestionRequest::id`] of the question it answers.
    id: String,
    /// For each part of the question, the indexes of the options chosen.
    picks: Vec<Vec<usize>>,
    /// For each part, the field for an answer of the user's own.
    texts: Vec<Entity<TextInput>>,
    _enter: Vec<Subscription>,
}

impl QuestionForm {
    #[cfg(test)]
    pub(super) fn texts(&self) -> &[Entity<TextInput>] {
        &self.texts
    }
}

impl ThreadView {
    /// Keeps the form for the question that waits first: a new one starts
    /// empty, and none is kept when nothing waits.
    pub(super) fn sync_question(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.transcript.pending_questions().first() else {
            self.question = None;
            return;
        };
        if self
            .question
            .as_ref()
            .is_some_and(|form| form.id == request.id)
        {
            return;
        }
        let request = request.clone();
        let style = InputStyle::compact(&self.theme, &self.metrics);
        let mut texts = Vec::new();
        let mut enter = Vec::new();
        for _ in &request.questions {
            let text = cx.new(|cx| {
                TextInput::new(style, cx)
                    .with_placeholder_key(muxy_ui::l10n::tr_key!("Type your answer"))
            });
            // Enter in a field sends the answers.
            enter.push(cx.subscribe(&text, |view: &mut Self, _, event, cx| {
                if matches!(event, InputEvent::Submitted) {
                    view.submit_question(cx);
                }
            }));
            texts.push(text);
        }
        self.question = Some(QuestionForm {
            id: request.id,
            picks: vec![Vec::new(); request.questions.len()],
            texts,
            _enter: enter,
        });
    }

    /// Chooses an option, or takes it back; choosing one of several that
    /// exclude each other replaces the choice.
    pub(super) fn pick_option(&mut self, question: usize, option: usize, cx: &mut Context<Self>) {
        let multi = self
            .transcript
            .pending_questions()
            .first()
            .and_then(|request| request.questions.get(question))
            .is_some_and(|question| question.multi_select);
        let Some(picks) = self
            .question
            .as_mut()
            .and_then(|form| form.picks.get_mut(question))
        else {
            return;
        };
        if let Some(at) = picks.iter().position(|chosen| *chosen == option) {
            picks.remove(at);
        } else if multi {
            picks.push(option);
        } else {
            *picks = vec![option];
        }
        cx.notify();
    }

    /// The answers as chosen and typed so far, one for each part.
    pub(super) fn question_answers(
        request: &QuestionRequest,
        form: &QuestionForm,
        cx: &gpui::App,
    ) -> Vec<QuestionAnswer> {
        request
            .questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let typed = form.texts[index].read(cx).text().trim().to_owned();
                QuestionAnswer {
                    selected: form.picks[index]
                        .iter()
                        .filter_map(|chosen| question.options.get(*chosen))
                        .map(|option| option.label.clone())
                        .collect(),
                    text: (question.allow_text && !typed.is_empty()).then_some(typed),
                }
            })
            .collect()
    }

    /// Sends the answers, when every part has one.
    pub(super) fn submit_question(&mut self, cx: &mut Context<Self>) {
        let (Some(request), Some(form)) = (
            self.transcript.pending_questions().first(),
            self.question.as_ref(),
        ) else {
            return;
        };
        let answers = Self::question_answers(request, form, cx);
        if answers
            .iter()
            .any(|answer| answer.selected.is_empty() && answer.text.is_none())
        {
            self.error = Some(tr!("Answer every question first").to_string());
            cx.notify();
            return;
        }
        let (Some(client), Some(session)) = (self.client.clone(), self.config.session) else {
            return;
        };
        let id = request.id.clone();
        let task =
            cx.background_spawn(async move { client.answer_question(session, id, Some(answers)) });
        Self::report(task, cx);
    }

    /// Tells the agent the user won't answer.
    fn decline_question(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(session), Some(request)) = (
            self.client.clone(),
            self.config.session,
            self.transcript.pending_questions().first(),
        ) else {
            return;
        };
        let id = request.id.clone();
        let task = cx.background_spawn(async move { client.answer_question(session, id, None) });
        Self::report(task, cx);
    }

    /// One part of the question: its header, text, options and text field.
    fn question_part(
        &self,
        index: usize,
        question: &muxy_protocol::Question,
        form: &QuestionForm,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut options = div().flex().flex_col().gap(metrics.spacing3());
        for (at, option) in question.options.iter().enumerate() {
            let chosen = form.picks[index].contains(&at);
            options = options.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(metrics.spacing4())
                    .child(self.button(
                        &format!("question-{index}-option-{at}"),
                        SharedString::from(option.label.clone()),
                        chosen,
                        move |view, cx| view.pick_option(index, at, cx),
                        cx,
                    ))
                    .when(!option.description.is_empty(), |row| {
                        row.child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(metrics.font_footnote())
                                .text_color(theme.fg_dim)
                                .child(SharedString::from(option.description.clone())),
                        )
                    }),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(metrics.spacing3())
            .when(!question.header.is_empty(), |part| {
                part.child(
                    div()
                        .text_size(metrics.font_footnote())
                        .text_color(theme.warning)
                        .child(SharedString::from(question.header.clone())),
                )
            })
            .child(SharedString::from(question.text.clone()))
            .when(question.multi_select, |part| {
                part.child(
                    div()
                        .text_size(metrics.font_footnote())
                        .text_color(theme.fg_dim)
                        .child(tr!("Choose any number")),
                )
            })
            .when(!question.options.is_empty(), |part| part.child(options))
            .when(question.allow_text, |part| {
                part.child(div().flex().child(form.texts[index].clone()))
            })
    }

    /// The card for the question that waits first, if one does.
    pub(super) fn question_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let request = self.transcript.pending_questions().first()?;
        let form = self
            .question
            .as_ref()
            .filter(|form| form.id == request.id)?;
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut parts = div().flex().flex_col().gap(metrics.spacing5());
        for (index, question) in request.questions.iter().enumerate() {
            parts = parts.child(self.question_part(index, question, form, cx));
        }
        let card = div()
            .id("thread-question")
            .debug_selector(|| "thread-question".into())
            .max_h(metrics.scaled(MAX_HEIGHT))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(metrics.spacing5())
            .p(metrics.spacing6())
            .rounded(metrics.radius_lg())
            .border_1()
            .border_color(theme.warning)
            .bg(theme.surface)
            .child(parts)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(metrics.spacing4())
                    .child(self.button(
                        "question-submit",
                        tr!("Submit"),
                        true,
                        Self::submit_question,
                        cx,
                    ))
                    .child(self.button(
                        "question-decline",
                        tr!("Decline"),
                        false,
                        Self::decline_question,
                        cx,
                    )),
            );
        Some(
            div()
                .flex_none()
                .child(self.column(card, metrics.spacing3()))
                .into_any_element(),
        )
    }
}
