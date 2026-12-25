//! Finds files of a thread's folder by a fuzzy query, for mentioning one
//! as `@path` in a prompt. A git checkout lists what git tracks or would
//! (`.gitignore` respected); another folder is walked, without hidden
//! folders, `node_modules` and `target`. Listings are kept a short while,
//! as each typed letter asks again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How long a folder's listing is used before it is listed again.
const KEEP: Duration = Duration::from_secs(30);
/// The most files listed in one folder.
const MAX_LISTED: usize = 50_000;
/// The deepest a walk goes.
const MAX_DEPTH: usize = 12;
/// Folders a walk leaves out besides hidden ones.
const SKIPPED: [&str; 3] = ["node_modules", "target", "__pycache__"];

type Listings = Mutex<HashMap<PathBuf, (Instant, Arc<Vec<String>>)>>;

fn listings() -> &'static Listings {
    static LISTINGS: OnceLock<Listings> = OnceLock::new();
    LISTINGS.get_or_init(Listings::default)
}

/// Up to `limit` files of `root` matching `query`, best first, as paths
/// relative to `root` with `/` between folders.
pub(crate) fn find(root: &Path, query: &str, limit: usize) -> Vec<String> {
    let files = listing(root);
    let query: Vec<char> = query
        .trim()
        .trim_start_matches('@')
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut found: Vec<(i64, &String)> = files
        .iter()
        .filter_map(|file| score(file, &query).map(|score| (score, file)))
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
    found
        .into_iter()
        .take(limit)
        .map(|(_, file)| file.clone())
        .collect()
}

fn listing(root: &Path) -> Arc<Vec<String>> {
    if let Some((at, files)) = listings()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(root)
        && at.elapsed() < KEEP
    {
        return Arc::clone(files);
    }
    let files = Arc::new(git_files(root).unwrap_or_else(|| walk(root)));
    let mut listings = listings().lock().unwrap_or_else(PoisonError::into_inner);
    listings.retain(|_, (at, _)| at.elapsed() < KEEP);
    listings.insert(root.to_path_buf(), (Instant::now(), Arc::clone(&files)));
    files
}

/// What git tracks in `root`, and untracked files it doesn't ignore;
/// `None` outside a checkout.
fn git_files(root: &Path) -> Option<Vec<String>> {
    use std::io::{BufRead, BufReader};
    // The checkout's own config could name a program for git to run
    // (`core.fsmonitor`); listing files must run nothing of the folder's.
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "core.fsmonitor=",
            "ls-files",
            "-co",
            "--exclude-standard",
            "-z",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut files = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        // Read as it comes, and no more than is kept.
        for path in BufReader::new(stdout).split(0) {
            let Ok(path) = path else { break };
            if let Ok(path) = String::from_utf8(path)
                && !path.is_empty()
            {
                files.push(path);
            }
            if files.len() >= MAX_LISTED {
                break;
            }
        }
    }
    if files.len() >= MAX_LISTED {
        let _ = child.kill();
        let _ = child.wait();
        return Some(files);
    }
    child
        .wait()
        .ok()
        .filter(std::process::ExitStatus::success)?;
    Some(files)
}

/// The files under `root`, breadth first.
fn walk(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut folders = std::collections::VecDeque::from([(root.to_path_buf(), 0_usize)]);
    while let Some((folder, depth)) = folders.pop_front() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if depth < MAX_DEPTH && !name.starts_with('.') && !SKIPPED.contains(&name) {
                    folders.push_back((path, depth + 1));
                }
            } else if kind.is_file()
                && let Ok(relative) = path.strip_prefix(root)
                && let Some(relative) = relative.to_str()
            {
                files.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
                if files.len() >= MAX_LISTED {
                    return files;
                }
            }
        }
    }
    files
}

/// How well `path` matches `query`, a lowercase subsequence; `None` when it
/// doesn't. Letters in the file name, at the start of a word and in a row
/// count more; longer paths a little less.
fn score(path: &str, query: &[char]) -> Option<i64> {
    let length = i64::try_from(path.len()).unwrap_or(i64::MAX);
    if query.is_empty() {
        return Some(-length);
    }
    let name_start = path.rfind('/').map_or(0, |slash| slash + 1);
    let mut score = 0_i64;
    let mut wanted = query.iter().peekable();
    let mut previous: Option<char> = None;
    let mut in_a_row = 0_i64;
    for (at, c) in path.char_indices() {
        let Some(&&next) = wanted.peek() else { break };
        let lower = c.to_lowercase().next().unwrap_or(c);
        if lower == next {
            wanted.next();
            let word_start = previous.is_none_or(|p| matches!(p, '/' | '_' | '-' | '.' | ' '))
                || (previous.is_some_and(char::is_lowercase) && c.is_uppercase());
            in_a_row += 1;
            score += 1 + in_a_row * 2;
            if word_start {
                score += 6;
            }
            if at >= name_start {
                score += 4;
            }
        } else {
            in_a_row = 0;
        }
        previous = Some(c);
    }
    if wanted.peek().is_some() {
        return None;
    }
    Some(score * 16 - length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(query: &str) -> Vec<char> {
        query.chars().collect()
    }

    #[test]
    fn the_file_name_and_word_starts_rank_first() {
        let files = [
            "docs/threads/overview.md",
            "crates/muxy-app/src/views/thread.rs",
            "crates/muxy-server/src/thread/live.rs",
            "README.md",
        ];
        let query = chars("thread");
        let mut ranked: Vec<_> = files
            .iter()
            .filter_map(|file| score(file, &query).map(|score| (score, *file)))
            .collect();
        ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
        assert_eq!(ranked[0].1, "crates/muxy-app/src/views/thread.rs");
        assert!(score("README.md", &query).is_none());
        assert!(score("crates/muxy-app/src/views/thread.rs", &chars("vthr")).is_some());
    }

    #[test]
    fn a_plain_folder_is_walked_without_hidden_and_build_folders() {
        let root = std::env::temp_dir().join(format!("atur-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for file in [
            "src/main.rs",
            ".git-like/x.rs",
            "node_modules/m.js",
            "target/t.rs",
            "a.md",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let mut files = walk(&root);
        files.sort();
        assert_eq!(files, ["a.md", "src/main.rs"]);
        assert_eq!(find(&root, "main", 10), ["src/main.rs"]);
        assert_eq!(find(&root, "", 1).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_checkout_lists_what_git_does() {
        let root = std::env::temp_dir().join(format!("atur-find-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            return;
        }
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.rs"), "").unwrap();
        // A program the checkout's config names never runs.
        let marker = root.join("ran");
        let script = root.join("build/monitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        git(&["config", "core.fsmonitor", script.to_str().unwrap()]);
        let mut files = git_files(&root).unwrap();
        files.sort();
        assert_eq!(files, [".gitignore", "src/lib.rs"]);
        assert!(!marker.exists(), "git ran the checkout's fsmonitor");
        let _ = std::fs::remove_dir_all(&root);
    }
}
