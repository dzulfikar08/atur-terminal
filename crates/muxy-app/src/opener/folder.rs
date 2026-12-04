//! Opening a project folder in an editor or the file manager, which a new
//! thread's card offers, here or on another computer over SSH.

use std::io;
use std::path::Path;

use muxy_app_core::opener::FileLocation;
use muxy_ui::tr;

use super::{Editor, FILE_MANAGER, FINDER, editors, finder, launch, open_url};

/// An app a project folder opens in: an editor found on this computer, or the
/// file manager.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FolderOpener {
    /// What a choice is remembered by: the editor's bundle ID, or the file
    /// manager's.
    pub(crate) id: String,
    pub(crate) name: String,
    /// The URL scheme that opens a folder of another computer over SSH, for
    /// the editors that have one.
    pub(crate) remote_scheme: Option<&'static str>,
}

/// The editors installed on this computer, best known first, then the file
/// manager.
pub(crate) fn folder_openers() -> Vec<FolderOpener> {
    editors()
        .iter()
        .map(|editor| FolderOpener {
            id: editor.bundle.clone(),
            name: editor_name(&editor.bundle),
            remote_scheme: remote_scheme(&editor.bundle),
        })
        .chain(std::iter::once(FolderOpener {
            id: FINDER.to_owned(),
            name: muxy_ui::l10n::translate(FILE_MANAGER).to_string(),
            remote_scheme: None,
        }))
        .collect()
}

/// Opens `folder` of this computer in the app `id` names.
pub(crate) fn open_folder(id: &str, folder: &Path) -> io::Result<()> {
    if id == FINDER {
        return launch(&finder(folder));
    }
    let editor: &Editor = editors()
        .iter()
        .find(|editor| editor.bundle == id)
        .ok_or_else(|| io::Error::other(tr!("That app is not installed.").to_string()))?;
    launch(&editor.command(
        &FileLocation {
            path: folder.to_owned(),
            line: None,
            column: None,
        },
        folder,
    ))
}

/// Opens `folder` of another computer, reached over SSH as `host`, in the
/// editor whose URL scheme is `scheme`.
pub(crate) fn open_remote_folder(scheme: &str, host: &str, folder: &Path) -> io::Result<()> {
    let uri = remote_folder_uri(scheme, host, folder).ok_or_else(|| {
        io::Error::other(tr!("That folder can't be opened remotely.").to_string())
    })?;
    open_url(&uri, None)
}

/// The link that has an editor with Remote-SSH open `folder` on `host`:
/// `vscode://vscode-remote/ssh-remote+host/path`. `None` for a relative
/// path or a host that is not a plain SSH name.
pub(crate) fn remote_folder_uri(scheme: &str, host: &str, folder: &Path) -> Option<String> {
    use std::fmt::Write;
    use std::os::unix::ffi::OsStrExt;

    if !folder.is_absolute() || !plain_host(host) {
        return None;
    }
    let mut path = String::new();
    for byte in folder.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(byte) {
            path.push(char::from(*byte));
        } else {
            write!(path, "%{byte:02X}").ok()?;
        }
    }
    Some(format!("{scheme}://vscode-remote/ssh-remote+{host}{path}"))
}

/// The host an editor's Remote-SSH reaches a server by, from the server's SSH
/// destination: a `~/.ssh/config` alias, `user@host`, or `ssh://user@host`.
/// `None` for anything else, such as a destination with a port, which a link
/// can't carry.
pub(crate) fn ssh_host(destination: &str) -> Option<String> {
    let destination = destination.trim();
    let destination = destination.strip_prefix("ssh://").unwrap_or(destination);
    let destination = destination.strip_suffix('/').unwrap_or(destination);
    plain_host(destination).then(|| destination.to_owned())
}

/// A name of letters, digits, `.`, `_` and `-`, optionally after one `user@`.
fn plain_host(host: &str) -> bool {
    let name = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    match host.split_once('@') {
        Some((user, host)) => name(user) && name(host),
        None => name(host),
    }
}

fn remote_scheme(bundle: &str) -> Option<&'static str> {
    match bundle {
        "com.microsoft.VSCode" => Some("vscode"),
        "com.microsoft.VSCodeInsiders" => Some("vscode-insiders"),
        "com.todesktop.230313mzl4w4u92" => Some("cursor"),
        _ => None,
    }
}

/// The name of the editor with `bundle`, as it is known.
fn editor_name(bundle: &str) -> String {
    let known = match bundle {
        "com.microsoft.VSCode" => "VS Code",
        "com.microsoft.VSCodeInsiders" => "VS Code Insiders",
        "com.vscodium" => "VSCodium",
        "com.todesktop.230313mzl4w4u92" => "Cursor",
        "dev.zed.Zed" => "Zed",
        "com.exafunction.windsurf" => "Windsurf",
        "com.qoder.ide" => "Qoder",
        "com.apple.dt.Xcode" => "Xcode",
        "com.jetbrainsFleet" => "Fleet",
        "com.panic.Nova" => "Nova",
        "com.sublimetext.4" => "Sublime Text",
        "com.barebones.bbedit" => "BBEdit",
        "com.macromates.TextMate" => "TextMate",
        "org.gnu.Emacs" => "Emacs",
        "org.aquamacs.Aquamacs" => "Aquamacs",
        "com.code.athas" => "Athas",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    // `com.jetbrains.WebStorm` is WebStorm.
    bundle.rsplit('.').next().unwrap_or(bundle).to_owned()
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[test]
    fn remote_links_carry_the_path_whole_and_refuse_odd_hosts() {
        assert_eq!(
            remote_folder_uri("vscode", "build-box", Path::new("/home/ada/my project#1")),
            Some("vscode://vscode-remote/ssh-remote+build-box/home/ada/my%20project%231".into())
        );
        assert_eq!(
            remote_folder_uri("cursor", "ada@10.0.0.7", Path::new("/srv/app")),
            Some("cursor://vscode-remote/ssh-remote+ada@10.0.0.7/srv/app".into())
        );
        // Bytes that are not UTF-8 are escaped, not dropped.
        let odd = std::ffi::OsStr::from_bytes(b"/tmp/\xff");
        assert_eq!(
            remote_folder_uri("vscode", "box", Path::new(odd)),
            Some("vscode://vscode-remote/ssh-remote+box/tmp/%FF".into())
        );
        for host in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a/b",
            "a?b",
            "@box",
            "ada@",
            "a@b@c",
            "box:22",
        ] {
            assert_eq!(
                remote_folder_uri("vscode", host, Path::new("/srv")),
                None,
                "{host}"
            );
        }
        assert_eq!(
            remote_folder_uri("vscode", "box", Path::new("srv/app")),
            None
        );
    }

    #[test]
    fn a_server_destination_gives_a_host_only_when_a_link_can_name_it() {
        assert_eq!(ssh_host("build-box"), Some("build-box".into()));
        assert_eq!(ssh_host("ada@build-box"), Some("ada@build-box".into()));
        assert_eq!(
            ssh_host(" ssh://ada@build-box/ "),
            Some("ada@build-box".into())
        );
        for destination in [
            "ssh://ada@build-box:2222",
            "ssh -J jump box",
            "",
            "-v",
            "ada@",
        ] {
            assert_eq!(ssh_host(destination), None, "{destination}");
        }
    }

    #[test]
    fn only_editors_with_remote_ssh_have_a_remote_scheme() {
        assert_eq!(remote_scheme("com.microsoft.VSCode"), Some("vscode"));
        assert_eq!(
            remote_scheme("com.todesktop.230313mzl4w4u92"),
            Some("cursor")
        );
        assert_eq!(remote_scheme("dev.zed.Zed"), None);
        assert_eq!(editor_name("dev.zed.Zed"), "Zed");
        assert_eq!(editor_name("com.jetbrains.WebStorm"), "WebStorm");
    }

    #[test]
    fn the_file_manager_is_always_offered_last() {
        let openers = folder_openers();
        let last = openers.last().expect("file manager");
        assert_eq!(last.id, FINDER);
        assert!(
            openers[..openers.len() - 1]
                .iter()
                .all(|opener| opener.id != FINDER)
        );
    }
}
