use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use muxy_server::ServerSettings;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct SettingsFile {
    default_shell: Option<PathBuf>,
    history_budget_bytes: u64,
    shell_integration: bool,
    /// `~/` is the user's home.
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_config_dir: Option<PathBuf>,
}

impl Default for SettingsFile {
    fn default() -> Self {
        let defaults = ServerSettings::default();
        Self {
            default_shell: defaults.default_shell,
            shell_integration: defaults.shell_integration,
            history_budget_bytes: defaults.history_budget_bytes,
            claude_config_dir: None,
        }
    }
}

/// `$HOME/x` as `~/x`, as it was most likely written.
fn shorten_home(path: PathBuf) -> PathBuf {
    match std::env::home_dir().and_then(|home| path.strip_prefix(&home).ok().map(Path::to_path_buf))
    {
        Some(rest) => Path::new("~").join(rest),
        None => path,
    }
}

/// `~/x` as `$HOME/x`; anything else as written.
fn expand_home(path: PathBuf) -> PathBuf {
    match (path.strip_prefix("~"), std::env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path,
    }
}

pub(crate) fn load(path: &Path) -> io::Result<ServerSettings> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let defaults =
                toml::to_string_pretty(&SettingsFile::default()).map_err(io::Error::other)?;
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return load(path),
                Err(error) => return Err(error),
            };
            file.write_all(defaults.as_bytes())?;
            defaults
        }
        Err(error) => return Err(error),
    };
    let settings: SettingsFile = toml::from_str(&contents).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    })?;
    let settings = ServerSettings {
        default_shell: settings.default_shell,
        shell_integration: settings.shell_integration,
        history_budget_bytes: settings.history_budget_bytes,
        claude_config_dir: settings.claude_config_dir.map(expand_home),
    };
    if settings
        .claude_config_dir
        .as_ref()
        .is_some_and(|folder| !folder.is_absolute())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "claude_config_dir must be an absolute path or start with ~/",
        ));
    }
    settings.document().validate().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid server settings: {error:?}"),
        )
    })?;
    Ok(settings)
}

pub(crate) fn save(path: &Path, settings: &ServerSettings) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let source = toml::to_string_pretty(&SettingsFile {
        default_shell: settings.default_shell.clone(),
        history_budget_bytes: settings.history_budget_bytes,
        shell_integration: settings.shell_integration,
        claude_config_dir: settings.claude_config_dir.clone().map(shorten_home),
    })
    .map_err(io::Error::other)?;
    let temporary = path.with_file_name(format!(
        ".server-{}-{}.tmp",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(source.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claude_config_folder_is_read_expanded_and_saved() {
        let directory = std::env::temp_dir().join(format!("atur-settings-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("folder");
        let path = directory.join("server.toml");
        fs::write(&path, "claude_config_dir = \"~/.claude-hub\"\n").expect("written");
        let settings = load(&path).expect("loaded");
        let home = std::env::home_dir().expect("home");
        assert_eq!(settings.claude_config_dir, Some(home.join(".claude-hub")));
        save(&path, &settings).expect("saved");
        assert!(
            fs::read_to_string(&path)
                .expect("read")
                .contains("claude_config_dir = \"~/.claude-hub\""),
            "saved as written"
        );
        assert_eq!(
            load(&path).expect("again").claude_config_dir,
            settings.claude_config_dir
        );

        fs::write(&path, "claude_config_dir = \"relative\"\n").expect("written");
        assert!(load(&path).is_err(), "a relative folder is refused");
        fs::write(&path, "shell_integration = true\n").expect("written");
        assert_eq!(load(&path).expect("loaded").claude_config_dir, None);
        let _ = fs::remove_dir_all(&directory);
    }
}
