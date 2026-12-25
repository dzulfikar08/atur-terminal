//! The Automations window: the user's Atur Cloud automations, listed and
//! edited from the desktop. Signing in opens the browser (`cloud::signin`);
//! every call to the cloud runs on a background executor.

mod form;
mod screens;

pub(in crate::views) use screens::when;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable, Subscription};
use muxy_ui::theme::{Metrics, Theme};
use muxy_ui::tr;

use crate::cloud::account::{self, Account, Store};
use crate::cloud::api::{self, Api, ApiError};
use crate::cloud::automation::{self, Automation, Draft, Features, Fields, Machine, Project, Run};
use crate::cloud::save::{self, Saved};
use crate::cloud::signin::{self, SignIn, SignInError};
use crate::cloud::t3_import::{Entry, Ledger};
use form::Form;

/// What the window asks of the app.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AutomationsEvent {
    Dismiss,
    /// Show the thread with this session number, if this computer has it.
    OpenThread(u64),
}

impl EventEmitter<AutomationsEvent> for AutomationsView {}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Screen {
    SignedOut,
    List,
    Detail(String),
    Form,
}

/// A line under the title: what happened, or what went wrong.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Notice {
    text: String,
    error: bool,
}

/// Shown once, after a webhook is made or its secret is rotated.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Secret {
    url: String,
    secret: String,
}

pub(crate) struct AutomationsView {
    theme: Theme,
    metrics: Metrics,
    store: Option<Store>,
    base: Result<String, String>,
    account: Option<Account>,
    screen: Screen,
    automations: Vec<Automation>,
    machines: Vec<Machine>,
    /// Each online machine's terminal projects.
    projects: HashMap<String, Vec<Project>>,
    /// What the cloud said it has when the list was last read.
    features: Features,
    /// An automation whose "Run now" waits to be confirmed.
    confirm_run: Option<String>,
    loaded: bool,
    runs: HashMap<String, Vec<Run>>,
    /// Automations made from T3 Code's scheduled tasks on this computer, by
    /// id, with what they do differently.
    from_t3: HashMap<String, Entry>,
    notice: Option<Notice>,
    /// Calls in flight that change something.
    working: usize,
    signing_in: Option<Arc<AtomicBool>>,
    /// The code the browser's consent page should show for this sign-in.
    sign_in_code: String,
    secret: Option<Secret>,
    confirm_delete: Option<String>,
    form: Option<Form>,
    /// The session of the thread the app shows, to continue it.
    active_thread: Option<u64>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for AutomationsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AutomationsView {
    pub(crate) fn new(
        theme: Theme,
        metrics: Metrics,
        active_thread: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = Store::default_location().ok();
        let account = store.as_ref().and_then(Store::load);
        Self::with_account(
            theme,
            metrics,
            (store, account),
            account::base_url(),
            active_thread,
            cx,
        )
    }

    fn with_account(
        theme: Theme,
        metrics: Metrics,
        (store, account): (Option<Store>, Option<Account>),
        base: Result<String, String>,
        active_thread: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Self {
        let screen = if account.is_some() {
            Screen::List
        } else {
            Screen::SignedOut
        };
        let mut view = Self {
            theme,
            metrics,
            store,
            base,
            account,
            screen,
            automations: Vec::new(),
            machines: Vec::new(),
            projects: HashMap::new(),
            features: Features::default(),
            confirm_run: None,
            loaded: false,
            runs: HashMap::new(),
            from_t3: HashMap::new(),
            notice: None,
            working: 0,
            signing_in: None,
            sign_in_code: String::new(),
            secret: None,
            confirm_delete: None,
            form: None,
            active_thread,
            focus: cx.focus_handle(),
            _subscriptions: Vec::new(),
        };
        view.reload(cx);
        view
    }

    /// Closes what the window shows, one step: a form or an automation goes
    /// back to the list, the list closes the window.
    pub(super) fn back(&mut self, cx: &mut Context<Self>) {
        self.confirm_delete = None;
        self.confirm_run = None;
        self.secret = None;
        match self.screen {
            Screen::Form => {
                let id = self.form.as_ref().and_then(|form| form.draft.id.clone());
                self.form = None;
                self.screen = id.map_or(Screen::List, Screen::Detail);
            }
            Screen::Detail(_) => self.screen = Screen::List,
            Screen::SignedOut | Screen::List => self.dismiss(cx),
        }
        cx.notify();
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.signing_in.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        cx.emit(AutomationsEvent::Dismiss);
    }

    fn say(&mut self, text: impl Into<String>, error: bool, cx: &mut Context<Self>) {
        self.notice = Some(Notice {
            text: text.into(),
            error,
        });
        cx.notify();
    }

    fn api(&self) -> Option<Api> {
        let base = self.base.as_ref().ok()?;
        Some(Api::new(base.clone(), self.account.as_ref()?))
    }

    /// Runs `work` on a background executor and hands its result to `done`.
    /// A session the cloud no longer knows signs the user out instead.
    fn call<T: Send + 'static>(
        &mut self,
        changes: bool,
        work: impl FnOnce(Api) -> Result<T, ApiError> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api() else {
            if let Err(error) = &self.base {
                self.say(error.clone(), true, cx);
            }
            return;
        };
        if changes {
            self.working += 1;
            cx.notify();
        }
        let task = cx.background_spawn(async move { work(api) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if changes {
                    view.working = view.working.saturating_sub(1);
                }
                match result {
                    Ok(value) => done(view, value, cx),
                    Err(ApiError::SignedOut) => view.session_ended(cx),
                    Err(ApiError::Failed(message)) => view.failed(message, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// An error of a call: on the form when one is open, else under the title.
    fn failed(&mut self, message: String, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            form.error = Some(message);
            form.error_field = None;
        } else {
            self.say(message, true, cx);
        }
    }

    /// The cloud ended the session: forget the token.
    fn session_ended(&mut self, cx: &mut Context<Self>) {
        if let Some(store) = &self.store {
            let _ = store.clear();
        }
        self.account = None;
        self.form = None;
        self.screen = Screen::SignedOut;
        self.automations.clear();
        self.loaded = false;
        self.say(
            tr!("Signed out of Atur, sign in again").to_string(),
            true,
            cx,
        );
    }

    /// Reads the automations and the machines again.
    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        self.call(
            false,
            move |api| {
                let listed = api.automations()?;
                let features = Features::from_list(&listed);
                // Without them, only the projects can't be chosen.
                let projects = api
                    .threads()
                    .map_or_default(|reply| Project::by_machine(&reply));
                let automations = Automation::list_from_json(&listed);
                // Without the names, machines show as their ids.
                let machines = api
                    .machines()
                    .map_or_default(|reply| Machine::list_from_json(&reply));
                let from_t3: HashMap<String, Entry> = Ledger::default_location()
                    .and_then(|ledger| ledger.load())
                    .unwrap_or_default()
                    .into_values()
                    .map(|entry| (entry.automation.clone(), entry))
                    .collect();
                Ok((automations, machines, from_t3, projects, features))
            },
            |view, (automations, machines, from_t3, projects, features), cx| {
                view.projects = projects;
                view.features = features;
                view.from_t3 = from_t3;
                view.automations = automations;
                view.machines = machines;
                view.loaded = true;
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.signing_in.is_some() {
            return;
        }
        let base = match &self.base {
            Ok(base) => base.clone(),
            Err(error) => {
                self.say(error.clone(), true, cx);
                return;
            }
        };
        let started = match SignIn::start() {
            Ok(started) => started,
            Err(error) => {
                self.say(
                    tr!("Could not start the sign-in: %@", &error.to_string()).to_string(),
                    true,
                    cx,
                );
                return;
            }
        };
        let url = started.url(&base);
        self.sign_in_code = started.confirmation();
        let cancel = signin::cancel_flag();
        self.signing_in = Some(Arc::clone(&cancel));
        self.notice = None;
        cx.open_url(&url);
        let task = cx.background_spawn(async move {
            let code = started
                .wait_for_code(signin::TIMEOUT, &cancel)
                .map_err(SignInFailure::Browser)?;
            api::exchange(&base, &code, started.verifier()).map_err(SignInFailure::Cloud)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| view.signed_in(result, cx));
        })
        .detach();
        cx.notify();
    }

    fn signed_in(&mut self, result: Result<Account, SignInFailure>, cx: &mut Context<Self>) {
        if self.signing_in.take().is_none() {
            return;
        }
        match result {
            Ok(account) => {
                if let Some(store) = &self.store
                    && let Err(error) = store.save(&account)
                {
                    self.say(
                        tr!("Could not save the sign-in: %@", &error.to_string()).to_string(),
                        true,
                        cx,
                    );
                    return;
                }
                self.account = Some(account);
                self.screen = Screen::List;
                self.notice = None;
                self.reload(cx);
            }
            Err(SignInFailure::Browser(SignInError::Denied)) => {
                self.say(
                    tr!("Sign-in was cancelled in the browser").to_string(),
                    true,
                    cx,
                );
            }
            Err(SignInFailure::Browser(SignInError::TimedOut)) => {
                self.say(
                    tr!("The browser did not come back in time; try again").to_string(),
                    true,
                    cx,
                );
            }
            Err(SignInFailure::Browser(SignInError::Cancelled)) => {}
            Err(
                SignInFailure::Browser(SignInError::Failed(message))
                | SignInFailure::Cloud(ApiError::Failed(message)),
            ) => {
                self.say(message, true, cx);
            }
            Err(SignInFailure::Cloud(ApiError::SignedOut)) => {
                self.say(tr!("The cloud refused the sign-in").to_string(), true, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.signing_in.take() {
            cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    /// Ends the session here and, as far as it can, in the cloud.
    pub(super) fn sign_out(&mut self, cx: &mut Context<Self>) {
        if let Some(api) = self.api() {
            cx.background_spawn(async move {
                let _ = api.sign_out();
            })
            .detach();
        }
        if let Some(store) = &self.store
            && let Err(error) = store.clear()
        {
            self.say(
                tr!("Could not forget the sign-in: %@", &error.to_string()).to_string(),
                true,
                cx,
            );
            return;
        }
        self.account = None;
        self.form = None;
        self.screen = Screen::SignedOut;
        self.automations.clear();
        self.loaded = false;
        self.notice = None;
        cx.notify();
    }

    pub(super) fn open_detail(&mut self, id: &str, cx: &mut Context<Self>) {
        self.screen = Screen::Detail(id.to_owned());
        self.confirm_delete = None;
        self.confirm_run = None;
        self.secret = None;
        self.notice = None;
        self.load_runs(id, cx);
        cx.notify();
    }

    fn load_runs(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_owned();
        let key = id.clone();
        self.call(
            false,
            move |api| {
                let reply = api.runs(&id)?;
                Ok(reply["runs"].as_array().map_or_default(|runs| {
                    runs.iter().filter_map(Run::from_json).collect::<Vec<_>>()
                }))
            },
            move |view, runs, _| {
                view.runs.insert(key, runs);
            },
            cx,
        );
    }

    fn replace(&mut self, reply: &serde_json::Value) {
        if let Some(changed) = Automation::from_json(&reply["automation"])
            && let Some(slot) = self
                .automations
                .iter_mut()
                .find(|slot| slot.id == changed.id)
        {
            *slot = changed;
        }
    }

    pub(super) fn set_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        if self.working > 0 {
            return;
        }
        let id = id.to_owned();
        self.notice = None;
        self.call(
            true,
            move |api| api.update(&id, &serde_json::json!({ "enabled": enabled })),
            |view, reply, _| view.replace(&reply),
            cx,
        );
    }

    /// Whether the last run may have started a thread the cloud didn't hear
    /// of.
    pub(super) fn may_have_started(&self, automation: &Automation) -> bool {
        self.runs
            .get(&automation.id)
            .and_then(|runs| runs.first())
            .or(automation.last_run.as_ref())
            .and_then(|run| run.detail.as_deref())
            .is_some_and(|detail| detail.contains(automation::MAY_HAVE_STARTED))
    }

    pub(super) fn run_now(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.working > 0 {
            return;
        }
        let unsure = self
            .automations
            .iter()
            .any(|automation| automation.id == id && self.may_have_started(automation));
        if unsure && self.confirm_run.as_deref() != Some(id) {
            self.confirm_run = Some(id.to_owned());
            cx.notify();
            return;
        }
        self.confirm_run = None;
        let id = id.to_owned();
        let again = id.clone();
        self.notice = None;
        self.call(
            true,
            move |api| api.run(&id),
            move |view, reply, cx| {
                let status = reply["run"]["status"].as_str().unwrap_or("started");
                let detail = reply["run"]["detail"].as_str().unwrap_or_default();
                let text = match (status, detail) {
                    ("started", _) => tr!("Started a run").to_string(),
                    (status, "") => tr!("The run %@", &screens::status_text(status)).to_string(),
                    (status, detail) => {
                        tr!("The run %@: %@", &screens::status_text(status), detail).to_string()
                    }
                };
                view.say(text, status != "started", cx);
                view.load_runs(&again, cx);
                view.reload(cx);
            },
            cx,
        );
    }

    pub(super) fn ask_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirm_delete = Some(id.to_owned());
        cx.notify();
    }

    pub(super) fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.confirm_delete = None;
        cx.notify();
    }

    pub(super) fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.working > 0 {
            return;
        }
        self.confirm_delete = None;
        let id = id.to_owned();
        let gone = id.clone();
        self.call(
            true,
            move |api| api.delete(&id),
            move |view, (), _| {
                view.automations.retain(|automation| automation.id != gone);
                view.runs.remove(&gone);
                view.screen = Screen::List;
            },
            cx,
        );
    }

    pub(super) fn rotate_secret(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.working > 0 {
            return;
        }
        let id = id.to_owned();
        let url = self
            .automations
            .iter()
            .find(|automation| automation.id == id)
            .and_then(|automation| automation.webhook_url.clone())
            .unwrap_or_default();
        self.call(
            true,
            move |api| api.rotate_secret(&id),
            move |view, reply, _| {
                if let Some(secret) = reply["secret"].as_str() {
                    view.secret = Some(Secret {
                        url,
                        secret: secret.to_owned(),
                    });
                }
            },
            cx,
        );
    }

    /// The thread of a run isn't one this computer lists.
    pub(crate) fn not_here(&mut self, cx: &mut Context<Self>) {
        self.say(
            tr!("That thread is not on this computer, or it is not in the thread list").to_string(),
            true,
            cx,
        );
    }

    /// The automations page of the cloud, for what the window can't edit.
    pub(super) fn open_web(&mut self, cx: &mut Context<Self>) {
        match &self.base {
            Ok(base) => cx.open_url(&format!("{base}/automations")),
            Err(error) => {
                let error = error.clone();
                self.say(error, true, cx);
            }
        }
    }

    pub(super) fn copy(&mut self, text: &str, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
        self.say(tr!("Copied %@", what).to_string(), false, cx);
    }

    pub(super) fn machine_name(&self, id: &str) -> String {
        self.machines
            .iter()
            .find(|machine| machine.id == id)
            .map_or_else(
                || id.chars().take(8).collect(),
                |machine| machine.name.clone(),
            )
    }

    /// Whether `project` of `machine` is Home, which holds no worktrees.
    pub(super) fn at_home(&self, machine: &str, project: Option<&str>) -> bool {
        project.is_none_or(|project| {
            self.projects
                .get(machine)
                .into_iter()
                .flatten()
                .any(|listed| listed.id == project && listed.home)
        })
    }

    /// The form for a new automation, or for `existing`.
    pub(super) fn open_form(&mut self, existing: Option<&str>, cx: &mut Context<Self>) {
        let automation = existing
            .and_then(|id| {
                self.automations
                    .iter()
                    .find(|automation| automation.id == id)
            })
            .cloned();
        let (draft, fields) = if let Some(automation) = &automation {
            Draft::of(automation)
        } else {
            let machine = self
                .machines
                .iter()
                .find(|machine| machine.online)
                .or(self.machines.first())
                .map_or_default(|machine| machine.id.clone());
            let fields = Fields {
                every: "1".into(),
                time: "09:00".into(),
                timezone: automation::local_timezone(),
                ..Fields::default()
            };
            (Draft::new(machine), fields)
        };
        let mut draft = draft;
        draft.at_home = self.at_home(&draft.machine, draft.project.as_deref());
        let mut fields = fields;
        // For switching an interval to a time of day.
        if fields.time.is_empty() {
            fields.time = "09:00".into();
        }
        if fields.timezone.is_empty() {
            fields.timezone = automation::local_timezone();
        }
        self.form = Some(Form::new(draft, &fields, &self.theme, self.metrics, cx));
        self.screen = Screen::Form;
        self.notice = None;
        self.secret = None;
        cx.notify();
    }

    /// Checks the form and sends it.
    pub(super) fn save(&mut self, cx: &mut Context<Self>) {
        if self.working > 0 {
            return;
        }
        let Some(form) = &mut self.form else {
            return;
        };
        let fields = form.fields(cx);
        let draft = form.draft.clone();
        let body = match &draft.id {
            Some(_) => draft.update_body(&fields),
            None => draft.create_body(&fields),
        };
        let body = match body {
            Ok(body) => body,
            Err(invalid) => {
                form.error = Some(invalid.text);
                form.error_field = invalid.field;
                cx.notify();
                return;
            }
        };
        form.error = None;
        form.error_field = None;
        let was = draft.was.clone();
        self.call(
            true,
            move |api| save::save(&api, was.as_deref(), &body),
            move |view, saved, cx| match saved {
                Saved::Done { reply, problem } => {
                    view.saved(&draft, &reply, cx);
                    if let Some(problem) = problem {
                        view.say(problem, true, cx);
                    }
                }
                Saved::Conflict(message) => {
                    view.failed(message, cx);
                    view.reload(cx);
                }
            },
            cx,
        );
    }

    fn saved(&mut self, draft: &Draft, reply: &serde_json::Value, cx: &mut Context<Self>) {
        self.form = None;
        let secret = reply["secret"].as_str().map(str::to_owned);
        if draft.id.is_some() {
            self.replace(reply);
        }
        let saved = Automation::from_json(&reply["automation"]);
        self.screen = match &saved {
            Some(saved) => Screen::Detail(saved.id.clone()),
            None => Screen::List,
        };
        if let Some(saved) = saved {
            if draft.id.is_none() {
                self.automations.insert(0, saved.clone());
            }
            if let (Some(secret), Some(url)) = (secret, saved.webhook_url) {
                self.secret = Some(Secret { url, secret });
            }
            self.load_runs(&saved.id, cx);
        }
        self.reload(cx);
    }
}

/// Why a sign-in failed: in the browser, or in the cloud's exchange.
enum SignInFailure {
    Browser(SignInError),
    Cloud(ApiError),
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext, px, size};
    use serde_json::json;

    use super::*;

    fn account() -> Account {
        Account {
            token: "tok".into(),
            email: "me@example.com".into(),
        }
    }

    fn automation(trigger: &str, config: &serde_json::Value) -> Automation {
        Automation::from_json(&json!({
            "id": "a1", "name": "Nightly", "enabled": true, "trigger": trigger,
            "config": config, "machine": "m1", "destination": "new", "thread": null,
            "agent": "claude", "model": null, "access": "ask", "prompt": "Check the build",
            "next_run_at": 4_000_000_000_000_i64, "last_run_at": null,
            "webhook_url": if trigger == "webhook" { json!("https://app.diatur.com/api/hooks/automations/a1") } else { json!(null) },
            "last_run": {"source": "manual", "status": "started", "thread": "m1~7", "created_at": 1}
        }))
        .unwrap()
    }

    /// A window on the view, with no cloud to call (a bad base address
    /// stops every call before it starts).
    fn open<'a>(
        cx: &'a mut TestAppContext,
        directory: &std::path::Path,
        signed_in: bool,
    ) -> (gpui::Entity<AutomationsView>, &'a mut VisualTestContext) {
        let store = Store::new(directory.join("atur-account.json"));
        if signed_in {
            store.save(&account()).unwrap();
        }
        let loaded = store.load();
        cx.add_window_view(move |_, cx| {
            AutomationsView::with_account(
                Theme::from_scheme(&muxy_ui::theme::ColorScheme::default()),
                Metrics::new(1.0),
                (Some(store), loaded),
                Err("offline in tests".into()),
                Some(9),
                cx,
            )
        })
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.simulate_resize(size(px(1000.0), px(800.0)));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_session_the_cloud_ended_is_forgotten_with_a_message(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        view.update(cx, |view, cx| {
            assert_eq!(view.screen, Screen::List);
            view.session_ended(cx);
            assert_eq!(view.screen, Screen::SignedOut);
            assert!(view.account.is_none());
            assert_eq!(
                view.notice.as_ref().map(|notice| notice.text.as_str()),
                Some("Signed out of Atur, sign in again")
            );
        });
        assert!(!directory.path().join("atur-account.json").exists());
        draw(cx);
        assert!(cx.debug_bounds("automations-sign-in").is_some());
        assert!(cx.debug_bounds("automations-notice").is_some());
    }

    #[gpui::test]
    fn signing_out_deletes_the_saved_token(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        view.update(cx, AutomationsView::sign_out);
        assert!(!directory.path().join("atur-account.json").exists());
        view.update(cx, |view, _| {
            assert_eq!(view.screen, Screen::SignedOut);
            assert!(view.account.is_none());
        });
    }

    #[gpui::test]
    fn without_an_account_the_window_asks_to_sign_in(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), false);
        draw(cx);
        assert!(cx.debug_bounds("automations-sign-in").is_some());
        view.update(cx, |view, _| assert!(view.signing_in.is_none()));
    }

    #[gpui::test]
    fn every_screen_draws_with_an_automation_of_each_kind(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        let kinds = [
            (
                "schedule",
                json!({"kind": "daily", "time": "07:30", "days": [1, 2], "timezone": "UTC"}),
            ),
            (
                "schedule",
                json!({"kind": "once", "at": 4_000_000_000_000_i64}),
            ),
            ("webhook", json!({"events": ["push"]})),
            ("issue", json!({"label_id": "l", "state_id": "s"})),
        ];
        for (trigger, config) in kinds {
            view.update(cx, |view, cx| {
                view.automations = vec![automation(trigger, &config)];
                view.machines = vec![Machine {
                    id: "m1".into(),
                    name: "workstation".into(),
                    online: true,
                    no_worktrees: false,
                }];
                view.loaded = true;
                view.screen = Screen::List;
                cx.notify();
            });
            draw(cx);
            assert!(
                cx.debug_bounds("automation-row-a1").is_some(),
                "{trigger} list"
            );
            view.update(cx, |view, cx| {
                view.runs.insert(
                    "a1".into(),
                    vec![
                        Run::from_json(&json!({"source": "webhook", "status": "failed",
                        "thread": null, "detail": "machine offline", "created_at": 1}))
                        .unwrap(),
                    ],
                );
                view.open_detail("a1", cx);
            });
            draw(cx);
            assert!(cx.debug_bounds("automations").is_some(), "{trigger} detail");
            view.update(cx, |view, cx| view.open_form(Some("a1"), cx));
            draw(cx);
            assert!(cx.debug_bounds("automations").is_some(), "{trigger} form");
            view.update(cx, AutomationsView::back);
        }
        view.update(cx, |view, cx| {
            view.secret = Some(Secret {
                url: "https://app.diatur.com/api/hooks/automations/a1".into(),
                secret: "whsec_x".into(),
            });
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("automations-secret").is_some());
    }

    #[gpui::test]
    fn the_form_stops_a_bad_automation_before_the_cloud_sees_it(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        view.update(cx, |view, cx| {
            view.machines = vec![Machine {
                id: "m1".into(),
                name: "workstation".into(),
                online: false,
                no_worktrees: false,
            }];
            view.open_form(None, cx);
            // Nothing typed yet: no name.
            view.save(cx);
            let error = view.form.as_ref().and_then(|form| form.error.clone());
            assert_eq!(
                error.as_deref(),
                Some("Give it a name of up to 120 characters")
            );
            assert_eq!(view.working, 0);
        });
        view.update(cx, |view, cx| {
            let form = view.form.as_ref().unwrap();
            // The machine defaults to the first one; the time to 09:00 and the zone to this computer's.
            assert_eq!(form.draft.machine, "m1");
            let fields = form.fields(cx);
            assert_eq!(fields.time, "09:00");
            assert!(!fields.timezone.is_empty());
            // Escape leaves the form for the list.
            view.back(cx);
            assert_eq!(view.screen, Screen::List);
            assert!(view.form.is_none());
        });
    }

    #[gpui::test]
    fn escape_steps_back_from_a_form_to_its_automation(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        view.update(cx, |view, cx| {
            view.automations = vec![automation("webhook", &json!({"events": []}))];
            view.open_detail("a1", cx);
            view.open_form(Some("a1"), cx);
            assert_eq!(view.screen, Screen::Form);
            view.back(cx);
            assert_eq!(view.screen, Screen::Detail("a1".into()));
            view.back(cx);
            assert_eq!(view.screen, Screen::List);
        });
    }

    #[gpui::test]
    fn deleting_asks_first_and_forgets_the_automation_only_after_the_cloud_agrees(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (view, cx) = open(cx, directory.path(), true);
        view.update(cx, |view, cx| {
            view.automations = vec![automation("webhook", &json!({"events": []}))];
            view.open_detail("a1", cx);
            view.ask_delete("a1", cx);
            assert_eq!(view.confirm_delete.as_deref(), Some("a1"));
            view.cancel_delete(cx);
            assert_eq!(view.confirm_delete, None);
            // The call can't start here, so nothing is removed.
            view.delete("a1", cx);
            assert_eq!(view.automations.len(), 1);
        });
    }
}
