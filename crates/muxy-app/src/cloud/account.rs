//! The Atur Cloud session this computer holds: where the cloud is, and the
//! token a sign-in gave, in a file only its owner can read.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use serde_json::{Value, json};

/// Where Atur Cloud lives unless `ATUR_URL` says otherwise.
pub(crate) const DEFAULT_URL: &str = "https://app.diatur.com";
/// Names the cloud's address for development.
pub(crate) const URL_VARIABLE: &str = "ATUR_URL";
const FILE: &str = "atur-account.json";

/// The session of a signed-in user.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Account {
    pub(crate) token: String,
    pub(crate) email: String,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("email", &self.email)
            .field("token", &"<hidden>")
            .finish()
    }
}

/// The cloud's address: `ATUR_URL` or [`DEFAULT_URL`], without a trailing
/// slash.
pub(crate) fn base_url() -> Result<String, String> {
    let configured = std::env::var(URL_VARIABLE).ok();
    check_base_url(configured.as_deref().unwrap_or(DEFAULT_URL))
}

/// `https://` addresses, and `http://localhost` for development; nothing
/// else, so a session token never crosses the network in the clear.
pub(crate) fn check_base_url(raw: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(raw.trim()).map_err(|_| format!("{URL_VARIABLE} is not a URL"))?;
    let local = url.scheme() == "http" && url.host_str() == Some("localhost");
    if (url.scheme() != "https" && !local)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(format!(
            "{URL_VARIABLE} must be an https:// address (or http://localhost)"
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// The account file.
#[derive(Clone, Debug)]
pub(crate) struct Store {
    path: PathBuf,
}

impl Store {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file in the app's data directory.
    pub(crate) fn default_location() -> io::Result<Self> {
        muxy_core::dirs::muxy_dir().map(|directory| Self::new(directory.join(FILE)))
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The saved account; none when there is no file or it can't be read.
    pub(crate) fn load(&self) -> Option<Account> {
        let value: Value = serde_json::from_slice(&fs::read(&self.path).ok()?).ok()?;
        let token = value["token"].as_str().filter(|token| !token.is_empty())?;
        Some(Account {
            token: token.to_owned(),
            email: value["email"].as_str().unwrap_or_default().to_owned(),
        })
    }

    /// Saves the account with mode 0600: written to a file of its own first,
    /// so the token is never readable by others, not even for a moment.
    pub(crate) fn save(&self, account: &Account) -> io::Result<()> {
        let bytes = json!({ "token": account.token, "email": account.email }).to_string();
        let mut staging = self.path.clone().into_os_string();
        staging.push(".tmp");
        let staging = PathBuf::from(staging);
        let _ = fs::remove_file(&staging);
        let written = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staging)?;
            file.write_all(bytes.as_bytes())?;
            file.sync_all()?;
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o600))?;
            fs::rename(&staging, &self.path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&staging);
        }
        written
    }

    /// Forgets the account.
    pub(crate) fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            token: "secret-token".into(),
            email: "me@example.com".into(),
        }
    }

    #[test]
    fn the_account_file_is_private_and_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join(FILE));
        assert_eq!(store.load(), None);
        store.save(&account()).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(store.load(), Some(account()));
        // Saving again replaces it and keeps the mode.
        let again = Account {
            token: "second".into(),
            email: String::new(),
        };
        store.save(&again).unwrap();
        assert_eq!(
            fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(store.load(), Some(again));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn signing_out_deletes_the_file_and_may_repeat() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join(FILE));
        store.save(&account()).unwrap();
        store.clear().unwrap();
        assert!(!store.path().exists());
        assert_eq!(store.load(), None);
        store.clear().unwrap();
    }

    #[test]
    fn a_file_without_a_token_is_no_account() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path().join(FILE));
        fs::write(store.path(), br#"{"token":"","email":"a"}"#).unwrap();
        assert_eq!(store.load(), None);
        fs::write(store.path(), b"not json").unwrap();
        assert_eq!(store.load(), None);
    }

    #[test]
    fn the_token_stays_out_of_debug_output() {
        assert!(!format!("{:?}", account()).contains("secret-token"));
    }

    #[test]
    fn only_https_and_localhost_reach_the_cloud() {
        assert_eq!(
            check_base_url("https://app.diatur.com/").unwrap(),
            "https://app.diatur.com"
        );
        assert_eq!(
            check_base_url("http://localhost:8787").unwrap(),
            "http://localhost:8787"
        );
        for refused in [
            "http://app.diatur.com",
            "http://127.0.0.1:8787",
            "ftp://app.diatur.com",
            "https://user:pass@app.diatur.com",
            "https://app.diatur.com/app",
            "https://app.diatur.com/?x=1",
            "app.diatur.com",
        ] {
            assert!(check_base_url(refused).is_err(), "{refused}");
        }
    }
}
