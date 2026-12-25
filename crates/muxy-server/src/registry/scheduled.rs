//! T3 Code's scheduled tasks, with what only this server knows about them:
//! the threads that continue their conversations and the projects of their
//! folders.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use muxy_protocol::{AgentProvider, ErrorCode, ProjectId, ScheduledTask};

use super::Registry;
use crate::ServerError;
use crate::thread::discover::AgentHome;
use crate::thread::{t3, t3_tasks};

impl Registry {
    pub(crate) fn scheduled_tasks(&self) -> Result<Vec<ScheduledTask>, ServerError> {
        let Some(database) = self.threads.t3_database() else {
            return Ok(Vec::new());
        };
        let unreadable = |error: &rusqlite::Error| {
            ServerError::new(
                ErrorCode::HistoryUnavailable,
                format!("could not read T3 Code's scheduled tasks: {error}"),
            )
        };
        let tasks = t3_tasks::list(&database, t3_tasks::local_timezone().as_deref())
            .map_err(|error| unreadable(&error))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
            .unwrap_or_default();
        let user_home = std::env::home_dir();
        let claude_home = match self.threads.default_home(AgentProvider::Claude) {
            Some(AgentHome::Folder(folder)) => Some(folder),
            _ => user_home.as_ref().map(|home| home.join(".claude")),
        };
        tasks
            .into_iter()
            .map(|found| {
                let mut task = found.wire;
                if let Some(source) = &found.conversation
                    && let Some(conversation) =
                        t3::find(&database, source).map_err(|error| unreadable(&error))?
                {
                    task.thread = self
                        .threads
                        .continuing(&conversation.source, &conversation.native);
                }
                if let Some(root) = found.root {
                    (task.atur_project, task.outer) = self.project_of(&root);
                }
                task.home_project = task.atur_project == Some(self.catalog.home());
                match task.schedule.as_str() {
                    "interval" => {
                        task.next_run = task
                            .at
                            .and_then(|at| t3_tasks::next_interval(at, task.every_ms, now));
                    }
                    "once" => {
                        task.next_run = task.at;
                        task.utc_offset = task.at.and_then(t3_tasks::utc_offset);
                    }
                    "fixed_time" if task.timezone.is_some() && !task.bad_days => {
                        task.next_run =
                            t3_tasks::next_daily(&task.time, &task.days, now, t3_tasks::utc_offset);
                    }
                    _ => {}
                }
                if task.agent == Some(AgentProvider::Claude) {
                    task.own_config = t3::instance_home(&database, &found.instance)
                        .filter(|folder| !same_folder(Some(folder), claude_home.as_ref()))
                        .map(|folder| shown(&folder));
                }
                Ok(task)
            })
            .collect()
    }

    /// The project whose folder is exactly `root` (symlinks resolved), else
    /// the folder of the closest project that only contains it. A bigger
    /// project is never used in its place; Home only for itself.
    fn project_of(&self, root: &Path) -> (Option<ProjectId>, Option<String>) {
        let root = resolved(root);
        let projects: Vec<(bool, ProjectId, PathBuf)> = self
            .catalog
            .projects()
            .into_iter()
            .map(|project| {
                let folder = Path::new(OsStr::from_bytes(&project.directory.0));
                (project.home, project.id, resolved(folder))
            })
            .collect();
        if let Some((_, id, _)) = projects
            .iter()
            .filter(|(_, _, folder)| *folder == root)
            .min_by_key(|(home, ..)| *home)
        {
            return (Some(*id), None);
        }
        let outer = projects
            .iter()
            .filter(|(home, _, folder)| !home && root.starts_with(folder))
            .max_by_key(|(_, _, folder)| folder.as_os_str().len())
            .map(|(_, _, folder)| shown(folder));
        (None, outer)
    }
}

fn resolved(folder: &Path) -> PathBuf {
    folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf())
}

fn same_folder(one: Option<&PathBuf>, other: Option<&PathBuf>) -> bool {
    one.zip(other)
        .is_some_and(|(one, other)| resolved(one) == resolved(other))
}

/// A folder as a reply may carry it: a long one is cut, never left out.
fn shown(folder: &Path) -> String {
    let text = folder.display().to_string();
    let mut end = text.len().min(muxy_protocol::MAX_LINK_TITLE);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
