//! Saved copies of a thread's folder, so the user can go back to how the
//! files were before a turn.
//!
//! A copy is a Git commit of everything Git would track in the folder (what
//! `git add -A` takes: changes, new files, deletions, `.gitignore` respected),
//! kept under a private reference `refs/atur/threads/<thread>/<turn>`. It is
//! made without touching what the user has: the files are added to an index
//! file of the server's own (`GIT_INDEX_FILE`), never the repository's, and
//! only a commit object and a reference under `refs/atur/` are written. The
//! branch, the index, the stash, `HEAD` and the working tree are not read for
//! writing or changed.
//!
//! Restoring a copy first saves how the folder is now, under a reference of
//! its own that is never reused, then writes back the files that differ and
//! deletes the files that did not exist then. Only files Git tracks or would
//! track are written or deleted, only inside the thread's folder, and ignored
//! files and `.git` are never touched. A path that would make Git or Atur
//! remove something it can't bring back (a folder where the copy had a file,
//! a link or file in the way, a folder that became a repository of its own)
//! is left as it is and reported. Nothing here resets, checks out or cleans
//! anything.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use muxy_protocol::SessionId;

use super::{Result, command, error, run, text};

/// Where the copies live in the repository.
const ROOT: &str = "refs/atur/threads";

/// Longest a copy may take before the folder counts as too big or too slow
/// to be saved.
pub(crate) const SAVE_LIMIT: Duration = Duration::from_secs(10);
/// Longest a restore may take for each of its Git steps.
const RESTORE_LIMIT: Duration = Duration::from_secs(60);

/// Git's mode of a submodule or an embedded repository: its files are not
/// the folder's to write.
const GITLINK: &[u8] = b"160000";

/// Why no copy was made.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Skipped {
    /// The folder is not in a Git checkout.
    NotGit,
    /// Saving the folder took longer than [`SAVE_LIMIT`].
    Slow,
    /// Git failed, with what it said.
    Failed(String),
}

impl Skipped {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::NotGit => "the folder is not a Git checkout".to_owned(),
            Self::Slow => "the folder is too big or too slow to save".to_owned(),
            Self::Failed(message) => message.clone(),
        }
    }
}

/// What a restore did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Restored {
    /// The reference that holds how the folder was before the restore.
    pub(crate) saved: String,
    /// Files written back.
    pub(crate) written: usize,
    /// Files that didn't exist then and were deleted.
    pub(crate) deleted: usize,
    /// Paths left as they are because writing or deleting them could have
    /// removed files the copy doesn't hold.
    pub(crate) left: Vec<String>,
}

/// Settings of a checkout's own that would change what the copy's Git
/// commands read or write: another index format, files left out of the
/// checkout, a cache or a program run to say what changed.
const NEUTRAL: [&str; 8] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.sparseCheckout=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.fsmonitor=false",
];

/// `rest` run with [`NEUTRAL`] before it.
fn neutral<'a>(rest: &[&'a str]) -> Vec<&'a str> {
    NEUTRAL
        .iter()
        .copied()
        .chain(rest.iter().copied())
        .collect()
}

/// The reference of a turn's copy.
pub(crate) fn turn_reference(thread: SessionId, number: u64) -> String {
    format!("{ROOT}/{:x}/{number}", thread.get())
}

/// The reference of the copy made before a restore to turn `number`; `at`
/// (Unix milliseconds) keeps one restore from replacing another's.
pub(crate) fn safety_reference(thread: SessionId, number: u64, at: u64) -> String {
    format!("{ROOT}/{:x}/before-revert-{number}-{at}", thread.get())
}

/// The reference of the copy made before putting back the files a restore
/// saved.
pub(crate) fn undo_reference(thread: SessionId, at: u64) -> String {
    format!("{ROOT}/{:x}/before-undo-{at}", thread.get())
}

/// Whether `reference` is one of `thread`'s copies, with nothing in it that
/// could name something else.
pub(crate) fn is_copy_of(thread: SessionId, reference: &str) -> bool {
    let prefix = format!("{ROOT}/{:x}/", thread.get());
    reference.strip_prefix(&prefix).is_some_and(|name| {
        !name.is_empty()
            && !name.contains("..")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            && Path::new(name)
                .extension()
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("lock"))
    })
}

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "Atur"),
    ("GIT_AUTHOR_EMAIL", "atur@localhost.invalid"),
    ("GIT_COMMITTER_NAME", "Atur"),
    ("GIT_COMMITTER_EMAIL", "atur@localhost.invalid"),
];

/// The top of the checkout `folder` is in, with symbolic links resolved.
fn toplevel(folder: &Path) -> Option<PathBuf> {
    let output = run(folder, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = text(&output).ok()?;
    std::fs::canonicalize(top).ok()
}

fn timed_out(failure: &crate::ServerError) -> bool {
    failure.message().contains("timed out")
}

/// A Git failure as the reason no copy was made.
fn skipped(failure: &crate::ServerError) -> Skipped {
    if timed_out(failure) {
        Skipped::Slow
    } else {
        Skipped::Failed(failure.message().to_owned())
    }
}

/// Removes an index file and the lock a killed Git left next to it.
fn forget_index(index: &Path) {
    let _ = std::fs::remove_file(index);
    let mut lock: OsString = index.as_os_str().to_owned();
    lock.push(".lock");
    let _ = std::fs::remove_file(lock);
}

/// Saves the files of `folder` under `reference` and returns the tree that
/// holds them. `index` is the server's own index file: kept between copies,
/// so that the next one only reads what changed.
pub(crate) fn save(
    folder: &Path,
    index: &Path,
    reference: &str,
    limit: Duration,
) -> std::result::Result<String, Skipped> {
    if toplevel(folder).is_none() {
        return Err(Skipped::NotGit);
    }
    let own_index = [("GIT_INDEX_FILE", index.as_os_str())];
    // Only what is in the thread's folder, even when it is part of a bigger
    // checkout. A checkout's own config could name a program for Git to run
    // (`core.fsmonitor`); saving files must run nothing of the folder's.
    let added = command::run_env(
        folder,
        &neutral(&["add", "-A", "--", "."]),
        &own_index,
        limit,
        None,
    );
    if let Err(failure) = added {
        // A Git that was stopped half way leaves an index nobody can trust.
        forget_index(index);
        return Err(skipped(&failure));
    }
    let tree = command::run_env(folder, &neutral(&["write-tree"]), &own_index, limit, None)
        .and_then(|output| text(&output))
        .map_err(|failure| skipped(&failure))?;
    let identity: Vec<(&str, &OsStr)> = IDENTITY
        .iter()
        .map(|(name, value)| (*name, OsStr::new(*value)))
        .collect();
    let commit = command::run_env(
        folder,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &tree,
            "-m",
            "Atur: files before a turn",
        ],
        &identity,
        limit,
        None,
    )
    .and_then(|output| text(&output))
    .map_err(|failure| skipped(&failure))?;
    command::run_env(
        folder,
        &["update-ref", "--no-deref", reference, &commit],
        &[],
        limit,
        None,
    )
    .map_err(|failure| {
        if timed_out(&failure) {
            remove_stale_lock(folder, reference);
        }
        skipped(&failure)
    })?;
    Ok(tree)
}

/// Removes the lock a stopped `update-ref` left next to Atur's own
/// `reference`, so the next copy of the turn isn't refused for it. Nothing
/// but a reference under [`ROOT`] is ever touched.
fn remove_stale_lock(folder: &Path, reference: &str) {
    let Some(name) = reference.strip_prefix(ROOT) else {
        return;
    };
    let relative = Path::new(name.trim_start_matches('/'));
    if name.is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return;
    }
    let Ok(common) = run(folder, &["rev-parse", "--git-common-dir"]).and_then(|out| text(&out))
    else {
        return;
    };
    let mut lock = folder
        .join(common)
        .join(ROOT)
        .join(relative)
        .into_os_string();
    lock.push(".lock");
    let _ = std::fs::remove_file(lock);
}

/// One difference between the saved tree and the folder as it is now.
struct Change {
    /// `A` (in the folder only), `D` (saved only), `M` or `T`.
    status: u8,
    /// The saved side's mode and the folder's, as Git prints them.
    modes: (Vec<u8>, Vec<u8>),
    path: Vec<u8>,
}

/// Parses `git diff-tree -r -z --raw --no-renames`.
fn changes(output: &[u8]) -> Result<Vec<Change>> {
    let mut fields = output.split(|byte| *byte == 0).filter(|f| !f.is_empty());
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        // `:100644 100644 <sha> <sha> M`
        let mut parts = header.split(|byte| *byte == b' ');
        let (Some(old), Some(new), Some(_), Some(_), Some(status)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(error("Git described the changes in a way Atur can't read"));
        };
        let Some(path) = fields.next() else {
            return Err(error("Git described the changes in a way Atur can't read"));
        };
        changes.push(Change {
            status: status.first().copied().unwrap_or(b'?'),
            modes: (old.strip_prefix(b":").unwrap_or(old).to_vec(), new.to_vec()),
            path: path.to_vec(),
        });
    }
    Ok(changes)
}

/// Whether a path of a tree may be written or deleted: relative, inside
/// `prefix`, with no `.`, `..` or `.git` in it.
fn inside(path: &Path, prefix: &Path) -> bool {
    path.starts_with(prefix)
        && path.components().all(|part| match part {
            Component::Normal(name) => !name.as_bytes().eq_ignore_ascii_case(b".git"),
            _ => false,
        })
}

/// Deletes `path` (relative to `top`) if it is a file or a link, and not
/// behind a link: a folder swapped for a link since the copy must not lead
/// the deletion out of the checkout.
fn delete_file(top: &Path, path: &Path) -> bool {
    let mut walked = top.to_path_buf();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        walked.push(part);
        let Ok(metadata) = std::fs::symlink_metadata(&walked) else {
            return false;
        };
        if parts.peek().is_some() {
            if !metadata.is_dir() {
                return false;
            }
        } else {
            return !metadata.is_dir() && std::fs::remove_file(&walked).is_ok();
        }
    }
    false
}

/// Removes the folders deleting `path` left empty, up to but not including
/// `root`. A folder with anything left in it (an ignored file) stays.
fn remove_empty_parents(top: &Path, path: &Path, root: &Path) {
    let mut folder = top.join(path);
    while folder.pop() && folder != top.join(root) && folder.starts_with(top.join(root)) {
        if std::fs::remove_dir(&folder).is_err() {
            break;
        }
    }
}

/// Whether `path` (relative to `top`) can be written or deleted without
/// taking anything else with it: no component on the way is a file or a link
/// (Git would remove it to make room), no folder below the thread's folder
/// (`prefix`) is a repository of its own, and a path to write is not a folder
/// now (Git removes a folder and everything in it, ignored files too, to
/// write a file in its place).
fn clear_of_trouble(top: &Path, prefix: &Path, path: &Path, writing: bool) -> bool {
    let inside_folder = prefix.components().count();
    let mut walked = top.to_path_buf();
    let mut parts = path.components().enumerate().peekable();
    while let Some((depth, part)) = parts.next() {
        walked.push(part);
        let metadata = match std::fs::symlink_metadata(&walked) {
            Ok(metadata) => metadata,
            // Nothing there: Git makes what is missing, and a deletion has
            // nothing to delete.
            Err(failure) => return writing && failure.kind() == std::io::ErrorKind::NotFound,
        };
        if parts.peek().is_none() {
            return !(writing && metadata.is_dir());
        }
        if !metadata.is_dir() {
            return false;
        }
        if depth >= inside_folder && std::fs::symlink_metadata(walked.join(".git")).is_ok() {
            return false;
        }
    }
    false
}

/// Writes the files `changes` name from the tree `wanted`, except those that
/// [`clear_of_trouble`] doesn't allow, which are added to `left`. Returns
/// how many were written.
fn write_files(
    folder: &Path,
    top: &Path,
    prefix: &Path,
    scratch: &Path,
    wanted: &str,
    changes: &[&Change],
    left: &mut Vec<String>,
) -> Result<usize> {
    let mut paths = Vec::new();
    let mut count = 0;
    for change in changes {
        let path = Path::new(OsStr::from_bytes(&change.path));
        if clear_of_trouble(top, prefix, path, true) {
            paths.extend_from_slice(&change.path);
            paths.push(0);
            count += 1;
        } else {
            left.push(path.to_string_lossy().into_owned());
        }
    }
    if count == 0 {
        return Ok(0);
    }
    let own = [("GIT_INDEX_FILE", scratch.as_os_str())];
    let outcome = command::run_env(
        folder,
        &neutral(&["read-tree", wanted]),
        &own,
        RESTORE_LIMIT,
        None,
    )
    .and_then(|_| {
        // From the top of the checkout, where the tree's paths start.
        command::run_env(
            top,
            &neutral(&["checkout-index", "-f", "-q", "-z", "--stdin"]),
            &own,
            RESTORE_LIMIT,
            Some(paths),
        )
    });
    forget_index(scratch);
    outcome.map(|_| count)
}

/// Makes the folder match the copy `target`, after saving it as it is now
/// under `safety`. `scratch` is a file for a temporary index; `index` is the
/// thread's own, as [`save`] takes it. Nothing is changed when the folder
/// can't be saved first. Files are written before others are deleted, except
/// where a path to write is under a file to delete or the other way round;
/// when a step fails, what was done stays done and the error says where the
/// safety copy is.
pub(crate) fn restore(
    folder: &Path,
    index: &Path,
    scratch: &Path,
    target: &str,
    safety: &str,
) -> Result<Restored> {
    let top = toplevel(folder).ok_or_else(|| error("The folder is not a Git checkout"))?;
    let canonical = std::fs::canonicalize(folder).map_err(error)?;
    let prefix = canonical
        .strip_prefix(&top)
        .map_err(|_| error("The folder is not inside its checkout"))?
        .to_path_buf();
    let wanted = run(
        folder,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{target}^{{tree}}"),
        ],
    )
    .and_then(|output| text(&output))
    .map_err(|_| error("The saved files are gone"))?;
    // The copy of how things are now comes first: when it can't be made,
    // nothing changes.
    let current = save(folder, index, safety, SAVE_LIMIT).map_err(|skipped| {
        error(format!(
            "Your current files could not be saved first ({}), so nothing was changed",
            skipped.describe()
        ))
    })?;
    let differences = changes(&command::run_env(
        folder,
        &neutral(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            &wanted,
            &current,
        ]),
        &[],
        RESTORE_LIMIT,
        None,
    )?)?;
    let allowed = |change: &Change| {
        inside(Path::new(OsStr::from_bytes(&change.path)), &prefix)
            && change.modes.0 != GITLINK
            && change.modes.1 != GITLINK
    };
    // Files in the folder now that the copy didn't have.
    let delete: Vec<&Change> = differences
        .iter()
        .filter(|change| change.status == b'A' && allowed(change))
        .collect();
    // Files that differ, or are gone: written from the copy.
    let write: Vec<&Change> = differences
        .iter()
        .filter(|change| matches!(change.status, b'M' | b'D' | b'T') && allowed(change))
        .collect();
    // A write and a deletion collide when one path is under the other: the
    // deletion has to come first to make room.
    let deleted_paths: std::collections::HashSet<&Path> = delete
        .iter()
        .map(|change| Path::new(OsStr::from_bytes(&change.path)))
        .collect();
    let under_a_deleted: std::collections::HashSet<&Path> = deleted_paths
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .collect();
    let (late, early): (Vec<&Change>, Vec<&Change>) = write.iter().partition(|change| {
        let path = Path::new(OsStr::from_bytes(&change.path));
        under_a_deleted.contains(path)
            || path.ancestors().skip(1).any(|a| deleted_paths.contains(a))
    });
    let stopped = |failure: crate::ServerError| {
        error(format!(
            "Restoring stopped part-way: {}. Your files from before are kept as {safety}",
            failure.message()
        ))
    };
    let mut left = Vec::new();
    let mut written =
        write_files(folder, &top, &prefix, scratch, &wanted, &early, &mut left).map_err(stopped)?;
    let mut deleted = 0;
    for change in &delete {
        let path = Path::new(OsStr::from_bytes(&change.path));
        if clear_of_trouble(&top, &prefix, path, false) && delete_file(&top, path) {
            deleted += 1;
            remove_empty_parents(&top, path, &prefix);
        } else {
            left.push(path.to_string_lossy().into_owned());
        }
    }
    written +=
        write_files(folder, &top, &prefix, scratch, &wanted, &late, &mut left).map_err(stopped)?;
    Ok(Restored {
        saved: safety.to_owned(),
        written,
        deleted,
        left,
    })
}

/// Deletes every copy of a thread, with the ones made before restores.
/// Failures are only logged: a thread being deleted is not held up by them.
pub(crate) fn prune(folder: &Path, thread: SessionId) {
    let prefix = format!("{ROOT}/{:x}/", thread.get());
    let listed = run(
        folder,
        &["for-each-ref", "--format=%(refname)", prefix.as_str()],
    );
    let Ok(listed) = listed else { return };
    for reference in listed
        .split(|byte| *byte == b'\n')
        .filter(|r| !r.is_empty())
    {
        let reference = OsString::from_vec(reference.to_vec());
        if let Err(failure) = run(
            folder,
            &[OsStr::new("update-ref"), OsStr::new("-d"), &reference],
        ) {
            log::warn!(
                "could not delete {}: {}",
                reference.to_string_lossy(),
                failure.message()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn scratch(name: &str) -> io::Result<PathBuf> {
        let folder = std::env::temp_dir().join(format!(
            "atur-checkpoint-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder)?;
        Ok(folder)
    }

    /// A folder swapped for a link must not lead a deletion out of the
    /// checkout, and a link is deleted as a link, not what it points to.
    #[test]
    fn deleting_never_follows_a_link_out_of_the_checkout() -> io::Result<()> {
        let top = scratch("links")?;
        let outside = scratch("outside")?;
        std::fs::write(outside.join("precious"), "keep")?;
        std::os::unix::fs::symlink(&outside, top.join("dir"))?;
        assert!(!delete_file(&top, Path::new("dir/precious")));
        assert!(outside.join("precious").exists());
        // The link itself is a file of the checkout.
        std::os::unix::fs::symlink(outside.join("precious"), top.join("link"))?;
        assert!(delete_file(&top, Path::new("link")));
        assert!(outside.join("precious").exists());
        // A folder is not deleted as a file.
        std::fs::create_dir(top.join("real"))?;
        assert!(!delete_file(&top, Path::new("real")));
        std::fs::remove_dir_all(top)?;
        std::fs::remove_dir_all(outside)
    }

    #[test]
    fn only_plain_paths_inside_the_folder_are_written_or_deleted() {
        let prefix = Path::new("app");
        assert!(inside(Path::new("app/src/main.rs"), prefix));
        assert!(!inside(Path::new("other/main.rs"), prefix));
        assert!(!inside(Path::new("app/../other"), prefix));
        assert!(!inside(Path::new("/etc/passwd"), prefix));
        assert!(!inside(Path::new("app/.git/config"), prefix));
        assert!(!inside(Path::new("app/sub/.GIT/hooks/pre-commit"), prefix));
        assert!(inside(Path::new("a/b"), Path::new("")));
    }

    #[test]
    fn git_output_of_changes_is_read_with_odd_paths() -> Result<()> {
        let output =
            b":100644 100755 aaaa bbbb M\0dir/odd name\n.txt\0:000000 100644 0000 cccc A\0new\0";
        let parsed = changes(output)?;
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].status, b'M');
        assert_eq!(parsed[0].path, b"dir/odd name\n.txt");
        assert_eq!(parsed[1].modes, (b"000000".to_vec(), b"100644".to_vec()));
        assert!(changes(b":100644 100644 a b M\0").is_err());
        Ok(())
    }

    /// A stopped `update-ref` leaves its lock; only Atur's own reference's
    /// lock is removed.
    #[test]
    fn a_stale_lock_of_aturs_own_reference_is_removed_and_no_other() -> io::Result<()> {
        let folder = scratch("lock")?;
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&folder)
            .status()?;
        let ours = turn_reference(
            SessionId::from(std::num::NonZeroU64::MIN.saturating_add(6)),
            1,
        );
        let lock = folder.join(".git").join(format!("{ours}.lock"));
        let user = folder.join(".git/refs/heads/main.lock");
        std::fs::create_dir_all(lock.parent().unwrap())?;
        std::fs::create_dir_all(user.parent().unwrap())?;
        std::fs::write(&lock, "")?;
        std::fs::write(&user, "")?;
        remove_stale_lock(&folder, "refs/heads/main");
        remove_stale_lock(&folder, &format!("{ROOT}/../../heads/main"));
        assert!(lock.exists() && user.exists());
        remove_stale_lock(&folder, &ours);
        assert!(!lock.exists());
        assert!(user.exists());
        std::fs::remove_dir_all(folder)
    }

    #[test]
    fn only_a_threads_own_copies_can_be_named() {
        let thread = SessionId::from(std::num::NonZeroU64::MIN.saturating_add(0x29));
        assert!(is_copy_of(
            thread,
            "refs/atur/threads/2a/before-revert-3-17"
        ));
        assert!(is_copy_of(thread, "refs/atur/threads/2a/4"));
        for refused in [
            "refs/atur/threads/2b/4",
            "refs/atur/threads/2a/",
            "refs/atur/threads/2a/../2b/4",
            "refs/atur/threads/2a/4.lock",
            "refs/atur/threads/2a/a/b c",
            "refs/heads/main",
        ] {
            assert!(!is_copy_of(thread, refused), "{refused}");
        }
    }

    /// What may be written or deleted: not through a file, a link or a
    /// repository of its own, and not over a folder.
    #[test]
    fn a_path_is_cleared_unless_it_would_take_more_than_itself() -> io::Result<()> {
        let top = scratch("clear")?;
        std::fs::create_dir_all(top.join("app/sub/.git"))?;
        std::fs::create_dir_all(top.join("app/plain/inner"))?;
        std::fs::write(top.join("app/file"), "x")?;
        std::fs::write(top.join("app/plain/inner/f"), "x")?;
        std::os::unix::fs::symlink(&top, top.join("app/link"))?;
        let prefix = Path::new("app");
        let ok = |path: &str, writing| clear_of_trouble(&top, prefix, Path::new(path), writing);
        assert!(ok("app/new/deeper/f", true));
        assert!(!ok("app/new/deeper/f", false));
        assert!(ok("app/plain/inner/f", true) && ok("app/plain/inner/f", false));
        assert!(!ok("app/plain", true));
        assert!(!ok("app/plain/inner", true));
        assert!(!ok("app/file/x", true) && !ok("app/link/x", true));
        assert!(!ok("app/sub/x", true) && !ok("app/sub/x", false));
        assert!(ok("app/file", true));
        std::fs::remove_dir_all(top)
    }
}
