//! Opening a file an agent's reply links to. A reply is not to be trusted
//! with what runs, so such a file is only ever shown: in the editor, or
//! selected in the file manager.

use std::io;
use std::path::{Path, PathBuf};

use muxy_app_core::opener::{FileLocation, OpenRequest, Target};
use muxy_app_core::settings::OpenerSettings;
use muxy_ui::tr;

use super::{Editor, Launch, editors, launch, open_with};

/// Files the system runs or installs when it opens them, refused even though
/// none is handed to the system.
const LAUNCHABLE: &[&str] = &[
    "action",
    "app",
    "appimage",
    "applescript",
    "bat",
    "command",
    "configprofile",
    "desktop",
    "dmg",
    "exe",
    "fileloc",
    "inetloc",
    "ipa",
    "jar",
    "jnlp",
    "mobileconfig",
    "mpkg",
    "msi",
    "pkg",
    "run",
    "scpt",
    "scptd",
    "shortcut",
    "terminal",
    "tool",
    "url",
    "webloc",
    "workflow",
    "xip",
];

/// The file `path` really is, when opening it only shows it: a plain file
/// that is no program. It reads the disk, so it runs on a worker.
fn shown(path: &Path) -> io::Result<PathBuf> {
    let missing = |_| {
        io::Error::new(
            io::ErrorKind::NotFound,
            tr!("%@ is not a file here.", path.display().to_string()).to_string(),
        )
    };
    // A link to a program is a program, and what is checked is what opens.
    let real = std::fs::canonicalize(path).map_err(missing)?;
    let metadata = std::fs::metadata(&real).map_err(missing)?;
    let extension = real
        .extension()
        .filter(|extension| !extension.is_empty())
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    #[cfg(unix)]
    let program = extension.is_none() && {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let program = false;
    let refused = !metadata.is_file()
        || program
        || extension.is_some_and(|extension| LAUNCHABLE.contains(&extension.as_str()));
    if refused {
        return Err(io::Error::other(
            tr!("That file can't be opened in an editor.").to_string(),
        ));
    }
    Ok(real)
}

/// Like [`super::open`], for a file a reply names: the default application is
/// never used, the file manager stands in for it.
pub(crate) fn open_linked(request: &OpenRequest, settings: &OpenerSettings) -> io::Result<()> {
    open_linked_with(request, settings, editors, launch)
}

fn open_linked_with<'a>(
    request: &OpenRequest,
    settings: &OpenerSettings,
    editors: impl FnOnce() -> &'a [Editor],
    launch: impl FnMut(&Launch) -> io::Result<()>,
) -> io::Result<()> {
    let Target::File(file) = &request.target else {
        return Err(io::Error::other(
            tr!("Opener does not support this resource").to_string(),
        ));
    };
    let mut settings = settings.clone();
    if settings.file == "system.application" {
        settings.file = "system.finder".into();
    }
    let request = OpenRequest {
        target: Target::File(FileLocation {
            path: shown(&file.path)?,
            ..file.clone()
        }),
        context: request.context.clone(),
    };
    open_with(&request, &settings, editors, launch)
}

#[cfg(all(test, unix))]
#[allow(clippy::expect_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use muxy_app_core::opener::OpenContext;

    use super::super::finder;
    use super::*;

    #[test]
    fn a_linked_file_is_shown_and_never_run() -> io::Result<()> {
        let folder = std::env::temp_dir().join(format!("atur-linked-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("Thing.app"))?;
        for name in [
            "a.rs",
            "go.",
            "tool",
            "go.command",
            "a.jnlp",
            "a.mobileconfig",
        ] {
            std::fs::write(folder.join(name), "x")?;
        }
        for name in ["go.", "tool"] {
            std::fs::set_permissions(folder.join(name), std::fs::Permissions::from_mode(0o755))?;
        }
        std::os::unix::fs::symlink(folder.join("go.command"), folder.join("innocent.txt"))?;
        std::os::unix::fs::symlink(folder.join("a.rs"), folder.join("alias.rs"))?;
        // The setting that would hand a file to the system.
        let settings = OpenerSettings {
            file: "system.application".into(),
            ..OpenerSettings::default()
        };
        let open = |name: &str| {
            let request = OpenRequest {
                target: Target::File(FileLocation {
                    path: folder.join(name),
                    line: None,
                    column: None,
                }),
                context: OpenContext {
                    project: muxy_app_core::ProjectId::new(),
                    pane: muxy_app_core::PaneId::new(),
                    server: muxy_app_core::ServerId::local(),
                    directory: folder.clone(),
                    project_directory: folder.clone(),
                },
            };
            let mut launched = Vec::new();
            let result = open_linked_with(
                &request,
                &settings,
                || &[],
                |command| {
                    launched.push(format!("{command:?}"));
                    Ok(())
                },
            );
            (result.is_ok(), launched)
        };
        let real = std::fs::canonicalize(folder.join("a.rs"))?;
        let revealed = vec![format!("{:?}", finder(&real))];
        assert_eq!(open("a.rs"), (true, revealed.clone()));
        assert_eq!(open("alias.rs"), (true, revealed), "what is checked opens");
        for name in [
            "go.",
            "tool",
            "go.command",
            "a.jnlp",
            "a.mobileconfig",
            "innocent.txt",
            "Thing.app",
            "missing.rs",
        ] {
            assert_eq!(open(name), (false, Vec::new()), "{name}");
        }
        std::fs::remove_dir_all(folder)
    }
}
