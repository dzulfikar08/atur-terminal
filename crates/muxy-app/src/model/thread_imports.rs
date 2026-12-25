//! Continuing T3 Code's conversations as agent threads: the server lists
//! them and starts a thread that resumes one; the app picks the project the
//! thread belongs to and opens it.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use gpui::{AppContext, Context, Entity, Focusable, Window};
use muxy_app_core::{ProjectId, ServerId};
use muxy_protocol::{ImportThread, ImportableThread, OperationId};
use muxy_ui::icon::Icon;
use muxy_ui::picker::{
    Picker, PickerConfig, PickerEvent, PickerItem, PickerLeading, PickerRow, PickerStatus,
};
use muxy_ui::tr;

use super::AppModel;
use crate::views::overlays::Overlay;
use crate::views::thread::provider_name;

const RUNNING_TITLE: &str = muxy_ui::l10n::tr_key!("T3 Code Is Still Running This");
const RUNNING_ACTION: &str = muxy_ui::l10n::tr_key!("Import Anyway");
const EVERYTHING_TITLE: &str = muxy_ui::l10n::tr_key!("Import Everything from T3 Code?");
const EVERYTHING_ACTION: &str = muxy_ui::l10n::tr_key!("Import Everything");

pub(crate) struct ImportPicker {
    pub(crate) server: ServerId,
    pub(crate) picker: Entity<Picker>,
    /// What the server listed; `None` while it is asked.
    pub(crate) conversations: Option<Vec<ImportableThread>>,
}

impl AppModel {
    /// Lists the conversations of T3 Code on the current project's server
    /// that a thread can continue.
    pub(crate) fn open_import_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let server = self.state.current_project().server_id;
        if !self.ready(server) {
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("%@ isn't connected.", &self.server_label(server)).to_string()),
                cx,
            );
            return;
        }
        let Some(client) = self.threads.clients.get(&server).cloned() else {
            self.thread_connection(server, cx);
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("Connecting to the server… Try again in a moment.").to_string()),
                cx,
            );
            return;
        };
        let picker = cx.new(|cx| {
            Picker::new(
                PickerConfig::new("thread-imports", tr!("Search T3 Code conversations…")),
                self.theme.clone(),
                self.metrics,
                cx,
            )
        });
        picker.focus_handle(cx).focus(window, cx);
        picker.update(cx, |picker, cx| {
            picker.set_status(PickerStatus::Loading(tr!("Reading T3 Code…")), cx);
        });
        self.overlay_subscription =
            Some(cx.subscribe(&picker, |model, _, event, cx| match event {
                PickerEvent::Confirmed(selection) => {
                    let Some(Overlay::ThreadImports(picker)) = &model.overlay else {
                        return;
                    };
                    let server = picker.server;
                    let chosen = picker
                        .conversations
                        .iter()
                        .flatten()
                        .find(|conversation| conversation.source == selection.id.as_ref());
                    let Some(chosen) = chosen.cloned() else {
                        return;
                    };
                    model.dismiss_overlay(cx);
                    if chosen.running && chosen.thread.is_none() {
                        model.confirm(
                            RUNNING_TITLE,
                            tr!("T3 Code's agent for “%@” is still running. Continuing it here as well makes two agents write to one conversation; stop it in T3 Code first.", &chosen.title).to_string(),
                            RUNNING_ACTION,
                            cx,
                            move |model, cx| model.import_conversation(server, chosen, cx),
                        );
                    } else {
                        model.import_conversation(server, chosen, cx);
                    }
                }
                PickerEvent::Dismissed => model.dismiss_overlay(cx),
                PickerEvent::QueryChanged { .. } => model.update_import_picker(cx),
                _ => {}
            }));
        self.overlay = Some(Overlay::ThreadImports(ImportPicker {
            server,
            picker,
            conversations: None,
        }));
        let task = cx.background_spawn(async move { client.list_imports() });
        cx.spawn(async move |model, cx| {
            let listed = task.await;
            let _ = model.update(cx, |model, cx| {
                let Some(Overlay::ThreadImports(picker)) = &mut model.overlay else {
                    return;
                };
                match listed {
                    Ok(conversations) => {
                        picker.conversations = Some(conversations);
                        model.update_import_picker(cx);
                    }
                    Err(error) => {
                        let message = tr!("Couldn't read T3 Code: %@", error.to_string());
                        picker.picker.update(cx, |picker, cx| {
                            picker.set_status(PickerStatus::Error(message), cx);
                        });
                    }
                }
            });
        })
        .detach();
    }

    /// Continues everything T3 Code has on the current project's server:
    /// its projects, with their names and icons, and its conversations as
    /// threads, after the user agrees.
    pub(crate) fn import_everything(&mut self, cx: &mut Context<Self>) {
        let server = self.state.current_project().server_id;
        if !self.ready(server) {
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("%@ isn't connected.", &self.server_label(server)).to_string()),
                cx,
            );
            return;
        }
        let Some(client) = self.threads.clients.get(&server).cloned() else {
            self.thread_connection(server, cx);
            self.show_toast(
                tr!("Agent threads unavailable").to_string(),
                Some(tr!("Connecting to the server… Try again in a moment.").to_string()),
                cx,
            );
            return;
        };
        self.confirm(
            EVERYTHING_TITLE,
            tr!("%@ adds T3 Code's projects with their names and icons, and continues every conversation that isn't archived or still running there. Their agents start when you first send a message.", &self.server_label(server)).to_string(),
            EVERYTHING_ACTION,
            cx,
            move |model, cx| {
                model.show_toast(
                    tr!("Importing from T3 Code…").to_string(),
                    None,
                    cx,
                );
                let task = cx.background_spawn(async move { client.import_all() });
                cx.spawn(async move |model, cx| {
                    let imported = task.await;
                    let _ = model.update(cx, |model, cx| match imported {
                        Ok(summary) => {
                            let (title, body) = summary_text(&summary);
                            model.show_toast(title, body, cx);
                            model.refresh_thread_lists(cx);
                        }
                        Err(error) => model.show_toast(
                            tr!("Couldn't import from T3 Code").to_string(),
                            Some(error.to_string()),
                            cx,
                        ),
                    });
                })
                .detach();
            },
        );
    }

    fn update_import_picker(&self, cx: &mut Context<Self>) {
        let Some(Overlay::ThreadImports(picker)) = &self.overlay else {
            return;
        };
        let Some(conversations) = &picker.conversations else {
            return;
        };
        let query = picker.picker.read(cx).query().to_lowercase();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        let items: Vec<_> = conversations
            .iter()
            .filter(|conversation| {
                query.is_empty()
                    || conversation.title.to_lowercase().contains(&query)
                    || conversation.project.to_lowercase().contains(&query)
            })
            .map(|conversation| {
                let mut row =
                    PickerRow::new(conversation.source.clone(), conversation.title.clone());
                row.leading = Some(PickerLeading::Icon(Icon::Sparkles));
                let mut detail = vec![
                    conversation.project.clone(),
                    provider_name(conversation.agent).to_owned(),
                ];
                if conversation.updated > 0 {
                    detail.push(ago(now.saturating_sub(conversation.updated)));
                }
                row.detail = Some(detail.join(" · ").into());
                row.badge = if conversation.thread.is_some() {
                    Some(tr!("In Atur"))
                } else if conversation.running {
                    Some(tr!("Running in T3"))
                } else if conversation.archived {
                    Some(tr!("Archived"))
                } else {
                    None
                };
                PickerItem::Row(row)
            })
            .collect();
        let status = if items.is_empty() {
            PickerStatus::Empty(if conversations.is_empty() {
                tr!("No T3 Code conversations on this server")
            } else {
                tr!("No matching conversations")
            })
        } else {
            PickerStatus::Ready
        };
        picker.picker.update(cx, |picker, cx| {
            picker.set_items(items, cx);
            picker.set_status(status, cx);
        });
    }

    /// Asks the server to continue `conversation` as a thread of the
    /// project it ran in, and shows the thread.
    fn import_conversation(
        &mut self,
        server: ServerId,
        conversation: ImportableThread,
        cx: &mut Context<Self>,
    ) {
        let directory = Path::new(std::ffi::OsStr::from_bytes(&conversation.directory.0));
        let root = Path::new(std::ffi::OsStr::from_bytes(&conversation.root.0));
        let Some(project) = self.import_project(server, directory, root) else {
            self.show_toast(
                tr!("Couldn't import the conversation").to_string(),
                Some(
                    tr!(
                        "%@ has no project for its folder.",
                        &self.server_label(server)
                    )
                    .to_string(),
                ),
                cx,
            );
            return;
        };
        let Some(client) = self.threads.clients.get(&server).cloned() else {
            return;
        };
        let agent = conversation.agent;
        let request = ImportThread {
            project,
            operation: OperationId::new(),
            source: conversation.source,
        };
        let task = cx.background_spawn(async move { client.import_thread(request) });
        cx.spawn(async move |model, cx| {
            let imported = task.await;
            let _ = model.update(cx, |model, cx| match imported {
                Ok(thread) => model.show_thread(thread.project, thread.id, agent, cx),
                Err(error) => model.show_toast(
                    tr!("Couldn't import the conversation").to_string(),
                    Some(error.to_string()),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// The project of `server` a conversation in `directory` belongs to:
    /// the one whose folder holds it most closely, else the one holding its
    /// project's `root` (T3 Code keeps worktrees elsewhere), else the
    /// server's Home.
    pub(crate) fn import_project(
        &self,
        server: ServerId,
        directory: &Path,
        root: &Path,
    ) -> Option<ProjectId> {
        let closest = |folder: &Path| {
            self.state
                .projects()
                .iter()
                .filter(|project| project.server_id == server && self.project_shown(project))
                .filter(|project| !project.home && folder.starts_with(&project.directory))
                .max_by_key(|project| project.directory.as_os_str().len())
                .map(|project| project.id)
        };
        closest(directory).or_else(|| closest(root)).or_else(|| {
            if server.is_local() {
                Some(self.state.home().id)
            } else {
                self.state.server_home(server).map(|home| home.id)
            }
        })
    }
}

/// The toast after an import of everything: what came over, then what
/// didn't.
fn summary_text(summary: &muxy_protocol::ImportSummary) -> (String, Option<String>) {
    let title = if summary.projects == 0 && summary.threads == 0 && summary.icons == 0 {
        if summary.failed > 0 || summary.running > 0 {
            tr!("Nothing imported from T3 Code").to_string()
        } else {
            tr!("Nothing new in T3 Code").to_string()
        }
    } else {
        tr!(
            "Imported %@ projects and %@ conversations",
            summary.projects.to_string(),
            summary.threads.to_string()
        )
        .to_string()
    };
    let mut notes = Vec::new();
    if summary.icons > 0 {
        notes.push(tr!("%@ projects got T3 Code's icon.", summary.icons.to_string()).to_string());
    }
    if summary.running > 0 {
        notes.push(
            tr!(
                "%@ still running in T3 Code were left there; stop them and import again.",
                summary.running.to_string()
            )
            .to_string(),
        );
    }
    if summary.failed > 0 {
        notes.push(
            tr!(
                "%@ couldn't be continued; their agent sessions aren't on this computer.",
                summary.failed.to_string()
            )
            .to_string(),
        );
    }
    (title, (!notes.is_empty()).then(|| notes.join(" ")))
}

/// How long ago, for a list: `5m`, `3h`, `2d`, `4w`.
pub(crate) fn ago(millis: u64) -> String {
    let minutes = millis / 60_000;
    match minutes {
        0 => tr!("now").to_string(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        1440..10080 => format!("{}d", minutes / 1440),
        _ => format!("{}w", minutes / 10080),
    }
}

#[cfg(test)]
mod tests {
    use super::{ago, summary_text};

    #[test]
    fn ages_read_short() {
        assert_eq!(ago(30_000), "now");
        assert_eq!(ago(5 * 60_000), "5m");
        assert_eq!(ago(3 * 3_600_000), "3h");
        assert_eq!(ago(2 * 86_400_000), "2d");
        assert_eq!(ago(30 * 86_400_000), "4w");
    }

    #[test]
    fn summaries_say_what_stayed_behind() {
        let empty = muxy_protocol::ImportSummary::default();
        assert_eq!(
            summary_text(&empty),
            ("Nothing new in T3 Code".to_owned(), None)
        );
        let some = muxy_protocol::ImportSummary {
            projects: 3,
            icons: 0,
            threads: 40,
            running: 2,
            failed: 0,
        };
        let (title, body) = summary_text(&some);
        assert_eq!(title, "Imported 3 projects and 40 conversations");
        assert!(body.unwrap().starts_with("2 still running"));
    }
}
