//! Saved copies of a thread's folder: saving and restoring leave the user's
//! branch, index, stash and reflog alone, restore the files a turn changed
//! and no others, and save how things were before restoring.

use super::*;
use crate::git::checkpoint::{self, Skipped};
use muxy_protocol::SessionId;
use std::num::NonZeroU64;
use std::time::Duration;

fn thread() -> SessionId {
    SessionId::from(NonZeroU64::new(42).unwrap())
}

fn git(repo: &Path, args: &[&str]) -> String {
    text(&run(repo, args).unwrap()).unwrap()
}

fn write(repo: &Path, name: &str, content: &str) {
    let file = repo.join(name);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

fn read(repo: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(repo.join(name)).ok()
}

/// A checkout with committed, ignored and staged files, and a stash; and the
/// server's own file for the index of its copies.
fn checkout() -> (Repo, PathBuf) {
    let repo = Repo::new(false);
    write(&repo.path, ".gitignore", "*.log\n");
    write(&repo.path, "edit.txt", "original\n");
    write(&repo.path, "gone.txt", "will be deleted\n");
    write(&repo.path, "same.txt", "unchanged\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-m", "base"]);
    // What the user has going: a stash, and a staged change.
    write(&repo.path, "same.txt", "stashed\n");
    git(&repo.path, &["stash", "push", "-m", "keep me"]);
    write(&repo.path, "staged.txt", "staged\n");
    git(&repo.path, &["add", "staged.txt"]);
    let index = repo.path.with_extension("snapshot-index");
    (repo, index)
}

/// What a copy must never change.
fn users_state(repo: &Path) -> Vec<String> {
    vec![
        git(repo, &["rev-parse", "HEAD"]),
        git(repo, &["branch", "--show-current"]),
        git(repo, &["ls-files", "-s"]),
        git(repo, &["stash", "list"]),
        git(repo, &["reflog", "--all"]),
        git(
            repo,
            &["for-each-ref", "refs/heads", "refs/stash", "refs/tags"],
        ),
    ]
}

#[test]
fn restoring_changes_only_what_the_turn_changed_and_keeps_the_users_repository() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "debug.log", "ignored, before\n");
    let before = users_state(dir);
    let status = git(dir, &["status", "--porcelain=v2"]);

    let turn = checkpoint::turn_reference(thread(), 0);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    // Saving changed nothing the user has.
    assert_eq!(users_state(dir), before);
    assert_eq!(git(dir, &["status", "--porcelain=v2"]), status);

    // The turn: edits, a deletion, new files (one in a new folder), a change
    // to an ignored file.
    write(dir, "edit.txt", "agent edit\n");
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    write(dir, "new.txt", "new\n");
    write(dir, "made/deep/new.txt", "new\n");
    write(dir, "debug.log", "ignored, after\n");
    write(dir, "staged.txt", "staged and edited\n");

    let safety = checkpoint::safety_reference(thread(), 0, 1_796_000_000_000);
    let restored = checkpoint::restore(
        dir,
        &index,
        &dir.with_extension("restore-index"),
        &turn,
        &safety,
    )
    .unwrap();

    assert_eq!(read(dir, "edit.txt").as_deref(), Some("original\n"));
    assert_eq!(read(dir, "gone.txt").as_deref(), Some("will be deleted\n"));
    assert_eq!(read(dir, "staged.txt").as_deref(), Some("staged\n"));
    assert_eq!(read(dir, "new.txt"), None);
    assert_eq!(read(dir, "made/deep/new.txt"), None);
    // The folders the new files left empty are gone, and ignored files are
    // never touched.
    assert!(!dir.join("made").exists());
    assert_eq!(read(dir, "debug.log").as_deref(), Some("ignored, after\n"));
    assert_eq!((restored.written, restored.deleted), (3, 2));

    // The branch, index, stash and reflog are what they were.
    assert_eq!(users_state(dir), before);
    assert_eq!(git(dir, &["status", "--porcelain=v2"]), status);
    // How the folder was before the restore is kept, and not as a stash,
    // branch or tag.
    assert_eq!(restored.saved, safety);
    assert_eq!(
        git(dir, &["show", &format!("{safety}:edit.txt")]),
        "agent edit"
    );
    assert_eq!(git(dir, &["show", &format!("{safety}:new.txt")]), "new");
    assert_eq!(
        git(dir, &["show", &format!("{safety}:made/deep/new.txt")]),
        "new"
    );
    assert!(
        git(dir, &["for-each-ref", "--format=%(refname)", "refs/atur"])
            .lines()
            .any(|line| line == safety)
    );
    let _ = std::fs::remove_file(index);
}

#[test]
fn a_second_restore_to_the_same_turn_keeps_the_first_ones_safety_copy() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    let turn = checkpoint::turn_reference(thread(), 1);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    let scratch = dir.with_extension("restore-index");
    write(dir, "edit.txt", "first mess\n");
    let first = checkpoint::safety_reference(thread(), 1, 100);
    checkpoint::restore(dir, &index, &scratch, &turn, &first).unwrap();
    write(dir, "edit.txt", "second mess\n");
    let second = checkpoint::safety_reference(thread(), 1, 200);
    checkpoint::restore(dir, &index, &scratch, &turn, &second).unwrap();
    assert_eq!(
        git(dir, &["show", &format!("{first}:edit.txt")]),
        "first mess"
    );
    assert_eq!(
        git(dir, &["show", &format!("{second}:edit.txt")]),
        "second mess"
    );
    let _ = std::fs::remove_file(index);
}

#[test]
fn a_folder_that_is_no_git_checkout_is_not_saved() {
    let folder = std::env::temp_dir().join(format!("atur-plain-{}", OperationId::new()));
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("file"), "x").unwrap();
    let index = folder.with_extension("snapshot-index");
    assert_eq!(
        checkpoint::save(
            &folder,
            &index,
            "refs/atur/threads/2a/0",
            checkpoint::SAVE_LIMIT
        ),
        Err(Skipped::NotGit)
    );
    assert!(!index.exists());
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_folder_that_takes_too_long_is_skipped_and_the_next_save_still_works() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    let turn = checkpoint::turn_reference(thread(), 2);
    assert_eq!(
        checkpoint::save(dir, &index, &turn, Duration::ZERO),
        Err(Skipped::Slow)
    );
    // Nothing half-written is left to trip the next save.
    assert!(!index.exists());
    assert!(!index.with_extension("snapshot-index.lock").exists());
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    let _ = std::fs::remove_file(index);
}

#[test]
fn nothing_changes_when_the_copy_to_restore_is_gone() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "edit.txt", "my work\n");
    write(dir, "new.txt", "mine\n");
    let error = checkpoint::restore(
        dir,
        &index,
        &dir.with_extension("restore-index"),
        &checkpoint::turn_reference(thread(), 99),
        &checkpoint::safety_reference(thread(), 99, 1),
    )
    .unwrap_err();
    assert!(error.message().contains("gone"), "{}", error.message());
    assert_eq!(read(dir, "edit.txt").as_deref(), Some("my work\n"));
    assert_eq!(read(dir, "new.txt").as_deref(), Some("mine\n"));
    // No safety copy of an untouched folder was made either.
    assert_eq!(git(dir, &["for-each-ref", "refs/atur"]), "");
    let _ = std::fs::remove_file(index);
}

#[test]
fn a_thread_in_a_folder_of_a_bigger_checkout_only_touches_its_own_folder() {
    let (repo, index) = checkout();
    let top = &repo.path;
    write(top, "outside.txt", "outside\n");
    write(top, "app/inside.txt", "inside\n");
    git(top, &["add", "-A"]);
    git(top, &["commit", "-m", "app"]);
    let dir = top.join("app");
    let turn = checkpoint::turn_reference(thread(), 3);
    checkpoint::save(&dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    write(top, "outside.txt", "edited by the user\n");
    write(top, "outside-new.txt", "also the user's\n");
    write(&dir, "inside.txt", "edited by the agent\n");
    write(&dir, "agent-new.txt", "new\n");
    checkpoint::restore(
        &dir,
        &index,
        &top.with_extension("restore-index"),
        &turn,
        &checkpoint::safety_reference(thread(), 3, 1),
    )
    .unwrap();
    assert_eq!(read(&dir, "inside.txt").as_deref(), Some("inside\n"));
    assert_eq!(read(&dir, "agent-new.txt"), None);
    assert_eq!(
        read(top, "outside.txt").as_deref(),
        Some("edited by the user\n")
    );
    assert_eq!(
        read(top, "outside-new.txt").as_deref(),
        Some("also the user's\n")
    );
    let _ = std::fs::remove_file(index);
}

#[test]
fn pruning_deletes_a_threads_copies_and_no_other_refs() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    let other = SessionId::from(NonZeroU64::new(43).unwrap());
    for reference in [
        checkpoint::turn_reference(thread(), 0),
        checkpoint::turn_reference(thread(), 1),
        checkpoint::safety_reference(thread(), 1, 5),
        checkpoint::turn_reference(other, 0),
    ] {
        checkpoint::save(dir, &index, &reference, checkpoint::SAVE_LIMIT).unwrap();
    }
    checkpoint::prune(dir, thread());
    assert_eq!(
        git(dir, &["for-each-ref", "--format=%(refname)", "refs/atur"]),
        checkpoint::turn_reference(other, 0)
    );
    // The branch is still there.
    assert_eq!(git(dir, &["branch", "--show-current"]), "main");
    let _ = std::fs::remove_file(index);
}

fn restore_to(dir: &Path, index: &Path, turn: &str, at: u64) -> checkpoint::Restored {
    checkpoint::restore(
        dir,
        index,
        &dir.with_extension("restore-index"),
        turn,
        &checkpoint::safety_reference(thread(), 7, at),
    )
    .unwrap()
}

/// Git removes a whole folder to write a file where it is, ignored files
/// included. A path that is a folder now is left alone and reported.
#[test]
fn a_file_that_became_a_folder_is_not_written_over_the_folders_ignored_files() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "logs", "was a file\n");
    let turn = checkpoint::turn_reference(thread(), 10);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    std::fs::remove_file(dir.join("logs")).unwrap();
    write(dir, "logs/new.txt", "the agent's\n");
    write(dir, "logs/precious.log", "ignored, only here\n");
    write(dir, "edit.txt", "agent edit\n");

    let restored = restore_to(dir, &index, &turn, 1);
    // The ignored file survives, and so does the folder around it.
    assert_eq!(
        read(dir, "logs/precious.log").as_deref(),
        Some("ignored, only here\n")
    );
    assert!(dir.join("logs").is_dir());
    assert_eq!(restored.left, ["logs"]);
    // The file the copy didn't have was deleted, the rest restored.
    assert_eq!(read(dir, "logs/new.txt"), None);
    assert_eq!(read(dir, "edit.txt").as_deref(), Some("original\n"));
    let _ = std::fs::remove_file(index);
}

#[test]
fn a_folder_of_only_ignored_files_is_kept_where_the_copy_had_a_file() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "cache", "was a file\n");
    let turn = checkpoint::turn_reference(thread(), 11);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    std::fs::remove_file(dir.join("cache")).unwrap();
    write(dir, "cache/a.log", "one\n");
    write(dir, "cache/deep/b.log", "two\n");

    let restored = restore_to(dir, &index, &turn, 1);
    assert_eq!(read(dir, "cache/a.log").as_deref(), Some("one\n"));
    assert_eq!(read(dir, "cache/deep/b.log").as_deref(), Some("two\n"));
    assert_eq!(restored.left, ["cache"]);
    assert_eq!((restored.written, restored.deleted), (0, 0));
    let _ = std::fs::remove_file(index);
}

/// A folder that became a file is replaced by the folder's files again:
/// the file is deleted first to make room.
#[test]
fn a_folder_that_became_a_file_is_restored_as_a_folder() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "docs/a.txt", "a\n");
    write(dir, "docs/deep/b.txt", "b\n");
    let turn = checkpoint::turn_reference(thread(), 12);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    std::fs::remove_dir_all(dir.join("docs")).unwrap();
    write(dir, "docs", "now a file\n");

    let restored = restore_to(dir, &index, &turn, 1);
    assert_eq!(read(dir, "docs/a.txt").as_deref(), Some("a\n"));
    assert_eq!(read(dir, "docs/deep/b.txt").as_deref(), Some("b\n"));
    assert!(restored.left.is_empty());
    let _ = std::fs::remove_file(index);
}

/// A folder swapped for a link since the copy leads nowhere: the link goes
/// (it is a file of the checkout), what it pointed to is never written to.
#[test]
fn a_folder_that_became_a_link_never_leads_a_write_out_of_the_checkout() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "d/a.txt", "a\n");
    let turn = checkpoint::turn_reference(thread(), 13);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    let outside = repo.path.with_extension("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("mine.txt"), "mine\n").unwrap();
    std::fs::remove_dir_all(dir.join("d")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("d")).unwrap();

    restore_to(dir, &index, &turn, 1);
    assert!(!outside.join("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("mine.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(read(dir, "d/a.txt").as_deref(), Some("a\n"));
    let _ = std::fs::remove_dir_all(outside);
    let _ = std::fs::remove_file(index);
}

/// A subfolder that became a repository of its own since the copy is not
/// written into.
#[test]
fn a_folder_that_became_a_repository_of_its_own_is_left_alone() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "sub/x.txt", "outer's\n");
    let turn = checkpoint::turn_reference(thread(), 14);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    // `sub` is its own repository now, with work of its own.
    let sub = dir.join("sub");
    git(&sub, &["init", "-b", "main"]);
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.invalid"]);
    git(&sub, &["config", "commit.gpgsign", "false"]);
    write(dir, "sub/x.txt", "inner's own work\n");
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-m", "inner"]);
    let inner_head = git(&sub, &["rev-parse", "HEAD"]);

    let restored = restore_to(dir, &index, &turn, 1);
    assert_eq!(
        read(dir, "sub/x.txt").as_deref(),
        Some("inner's own work\n")
    );
    assert_eq!(git(&sub, &["rev-parse", "HEAD"]), inner_head);
    assert_eq!(git(&sub, &["status", "--porcelain"]), "");
    assert_eq!(restored.left, ["sub/x.txt"]);
    let _ = std::fs::remove_file(index);
}

/// Files are written before others are deleted: when writing fails, nothing
/// was deleted yet, and the error says where the files from before are.
#[test]
fn a_restore_that_fails_while_writing_deletes_nothing_and_names_the_safety_copy() {
    use std::os::unix::fs::PermissionsExt;
    let (repo, index) = checkout();
    let dir = &repo.path;
    write(dir, "locked/f.txt", "original\n");
    let turn = checkpoint::turn_reference(thread(), 15);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    write(dir, "locked/f.txt", "agent edit\n");
    write(dir, "agent-new.txt", "the agent's\n");
    let locked = dir.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(locked.join("probe"), "").is_ok() {
        // Permissions don't stop this user (root): nothing to show.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let safety = checkpoint::safety_reference(thread(), 7, 1);
    let failure = checkpoint::restore(
        dir,
        &index,
        &dir.with_extension("restore-index"),
        &turn,
        &safety,
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let message = failure.unwrap_err().message().to_owned();
    assert!(message.contains(&safety), "{message}");
    assert_eq!(read(dir, "agent-new.txt").as_deref(), Some("the agent's\n"));
    assert_eq!(
        git(dir, &["show", &format!("{safety}:agent-new.txt")]),
        "the agent's"
    );
    let _ = std::fs::remove_file(index);
}

/// Splitting the index, sparse checkouts, an untracked cache and a program
/// to ask what changed are a checkout's own; a copy reads none of them.
#[test]
fn a_checkouts_own_settings_do_not_change_what_is_saved_and_restored() {
    let (repo, index) = checkout();
    let dir = &repo.path;
    git(dir, &["config", "core.splitIndex", "true"]);
    git(dir, &["config", "core.untrackedCache", "true"]);
    git(dir, &["config", "core.sparseCheckout", "true"]);
    let marker = dir.with_extension("hook-ran");
    git(
        dir,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}; exit 1", marker.display()),
        ],
    );
    write(dir, "edit.txt", "original again\n");
    let turn = checkpoint::turn_reference(thread(), 16);
    checkpoint::save(dir, &index, &turn, checkpoint::SAVE_LIMIT).unwrap();
    write(dir, "edit.txt", "agent edit\n");
    let restored = restore_to(dir, &index, &turn, 1);
    assert_eq!(read(dir, "edit.txt").as_deref(), Some("original again\n"));
    assert_eq!(restored.written, 1);
    assert!(!marker.exists());
    let _ = std::fs::remove_file(index);
}
