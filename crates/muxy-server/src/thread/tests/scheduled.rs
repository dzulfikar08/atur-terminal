use std::os::unix::ffi::OsStrExt;

use super::*;

const SCHEDULED: &str = "ALTER TABLE projection_projects ADD COLUMN scripts_json TEXT;
CREATE TABLE scheduled_tasks (
    task_id TEXT PRIMARY KEY, title TEXT, prompt TEXT, enabled INTEGER,
    schedule_json TEXT, project_id TEXT, thread_id TEXT,
    workspace_strategy_json TEXT, model_selection_json TEXT, runtime_mode TEXT,
    interaction_mode TEXT, next_run_at TEXT, thread_mode TEXT, gate_script TEXT,
    send_mode TEXT);";

/// A scheduled task bound to a conversation names the thread that continues
/// it, and only a folder that is a project gets one.
#[test]
fn a_scheduled_task_finds_its_thread_and_project() {
    let fixture = Fixture::memory();
    let native = "5ca11941-b34c-4721-8ab8-1aa868bf200b";
    let config = fixture.root.join("claude-hub");
    let sessions = config
        .join("projects")
        .join(discover::claude_project(&fixture.root));
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join(format!("{native}.jsonl")), "").unwrap();
    *fixture
        .registry
        .threads
        .agents
        .places
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(discover::Places {
        claude: vec![discover::ClaudePlace {
            provider: AgentProvider::Claude,
            home: discover::AgentHome::Folder(config.clone()),
            folder: config,
        }],
        codex: None,
    });
    let database = t3_database(&fixture.root, native);
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch(&format!(
            r#"{SCHEDULED}
               INSERT INTO scheduled_tasks VALUES
                 ('s1', 'Daily', 'Go', 1, '{{"type":"fixed_time","timeOfDay":"09:00"}}', 'p1', 't1',
                  '{{"type":"root"}}', '{{"instanceId":"claudeAgent"}}', 'full-access', 'default',
                  NULL, 'continue', NULL, 'queue');"#
        ))
        .unwrap();
    *fixture
        .registry
        .threads
        .t3_database
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(database);

    let task = fixture.registry.scheduled_tasks().unwrap().remove(0);
    assert_eq!(task.thread, None);
    // Never Home for a folder that isn't a project.
    assert_eq!(task.atur_project, None);
    assert!(task.next_run.is_some());
    let info = fixture
        .registry
        .import_thread(
            &muxy_protocol::ImportThread {
                project: fixture.registry.home_project(),
                operation: OperationId::new(),
                source: "t1".to_owned(),
            },
            None,
        )
        .unwrap();
    fixture.registry.import_all().unwrap();
    let task = fixture.registry.scheduled_tasks().unwrap().remove(0);
    assert_eq!(task.thread, Some(info.id));
    assert!(
        task.atur_project
            .is_some_and(|project| project != fixture.registry.home_project())
    );
}

/// A folder inside a bigger project is not that project: the task is told
/// apart until the folder is a project itself, however it is spelled.
#[test]
fn a_scheduled_task_never_takes_a_bigger_project() {
    let fixture = Fixture::memory();
    let inner = fixture.root.join("outer/inner");
    fs::create_dir_all(&inner).unwrap();
    let database = t3_database(&fixture.root, "x");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch(&format!(
            r#"{SCHEDULED}
               INSERT INTO projection_projects VALUES
                 ('p2', 'inner', '{inner}', NULL, NULL, NULL, NULL);
               INSERT INTO scheduled_tasks VALUES
                 ('s1', 'Daily', 'Go', 1, '{{"type":"fixed_time","timeOfDay":"09:00"}}', 'p2', NULL,
                  '{{"type":"root"}}', '{{"instanceId":"claudeAgent"}}', 'full-access', 'default',
                  NULL, 'new_thread', NULL, 'queue');"#,
            inner = inner.display()
        ))
        .unwrap();
    *fixture
        .registry
        .threads
        .t3_database
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(database);
    let add = |folder: &std::path::Path| {
        fixture
            .registry
            .mutate_project(&muxy_protocol::ProjectIntent {
                operation: OperationId::new(),
                mutation: muxy_protocol::ProjectMutation::Create(
                    muxy_protocol::ProjectDescriptor::new(
                        ServerPath(folder.as_os_str().as_bytes().to_vec()),
                        std::iter::empty(),
                    ),
                ),
            })
            .unwrap();
    };

    add(&fixture.root.join("outer"));
    let task = fixture.registry.scheduled_tasks().unwrap().remove(0);
    assert_eq!(task.atur_project, None);
    assert!(task.outer.is_some_and(|outer| outer.ends_with("/outer")));
    assert_eq!(task.folder, inner.display().to_string());

    // The same folder by another name counts.
    let link = fixture.root.join("link");
    std::os::unix::fs::symlink(&inner, &link).unwrap();
    add(&link);
    let task = fixture.registry.scheduled_tasks().unwrap().remove(0);
    assert!(task.atur_project.is_some());
    assert_eq!(task.outer, None);
}
